#include "internal.h"
#include "thufur/sm5.h"

static int define_shader(void *opaque, uint32_t stage, const uint8_t *tokens,
                         size_t bytes, void (*notify)(void *), void *user,
                         void **handle)
{
    if (stage < 3 || stage > 5 || !handle) {
        return -1;
    }
    @autoreleasepool {
        MetalShader *shader = nil;
        int result = shader_acquire(opaque, UINT32_MAX, stage, tokens, bytes,
                                    notify, user, &shader);
        if (!result) {
            *handle = (__bridge_retained void *)shader;
        }
        return result;
    }
}

static void release_shader(void *handle)
{
    CFBridgingRelease(handle);
}

id<MTLComputePipelineState> indirect_pipeline(MetalContext *r, NSString *name)
{
    if (!r->indirectShader) {
        if (defer_draw(r)) {
            return nil;
        }
        id<MTLLibrary> library = builtin_library(
            r->device,
            [NSString stringWithFormat:@"%s\n%s", thufur_stream_source(),
                                       thufur_indirect_source()],
            "indirect");
        if (!library) {
            return nil;
        }
        r->indirectShader = [MetalShader new];
        r->indirectShader.library = library;
    }
    return compute_pipeline(r, r->indirectShader, name);
}

/* One owned copy of a dispatch, for the worker to run behind queued draws. */
typedef struct {
    ThufurSM5Dispatch dispatch;
    ThufurRootBlock root;
    ThufurSM5Sampler samplers[THUFUR_DX_SAMPLERS];
    unsigned char data[];
} DispatchSnapshot;

static int dispatch_now(void *opaque, const ThufurSM5Dispatch *d);

/* While draws are still encoding on the worker, a dispatch takes its turn
 * behind them instead of holding this thread until they are done; it reports
 * at the packet's seal, as they do. A selected query counts what runs while it
 * is selected, so such a dispatch still runs here. */
static int dispatch(void *opaque, const ThufurSM5Dispatch *d)
{
    MetalContext *r = (__bridge MetalContext *)opaque;
    if (!r || !d || !d->shader || d->constant_count > 256 ||
        (d->constant_count && !d->constants) ||
        (d->resource_count && (!d->resources || !d->samplers)) ||
        (d->memory_count && !d->memory)) {
        return -1;
    }
    if (atomic_load(&r->drawQueued) &&
        pthread_equal(pthread_self(), r->drawThread) && !r->querySelected &&
        !r->statisticsSelected && d->memory_count <= THUFUR_STORAGE_BINDINGS &&
        d->resource_count <= THUFUR_DX_RESOURCE_BINDINGS &&
        d->classes.count <= THUFUR_SHADER_CLASS_INSTANCES &&
        (!d->classes.count || d->classes.instances)) {
        @autoreleasepool {
            size_t memory = d->memory_count * sizeof(*d->memory),
                   resources = d->resource_count * sizeof(*d->resources),
                   constants = d->constant_count * 16,
                   classes = d->classes.count * 8;
            NSMutableData *storage = [NSMutableData
                dataWithLength:sizeof(DispatchSnapshot) + memory + resources +
                               constants + classes];
            DispatchSnapshot *snapshot = storage.mutableBytes;
            snapshot->dispatch = *d;
            /* Pointers first, then words, so each array stays aligned. */
            unsigned char *next = snapshot->data;
            NSMutableArray *held =
                [NSMutableArray arrayWithObject:(__bridge id)d->shader];
            if (memory) {
                memcpy(next, d->memory, memory);
                snapshot->dispatch.memory = (const ThufurSM5Memory *)next;
                next += memory;
                for (uint32_t i = 0; i < d->memory_count; i++) {
                    if (d->memory[i].buffer) {
                        [held addObject:(__bridge id)d->memory[i].buffer];
                    }
                    if (d->memory[i].counter) {
                        [held addObject:(__bridge id)d->memory[i].counter];
                    }
                }
            }
            if (resources) {
                memcpy(next, d->resources, resources);
                snapshot->dispatch.resources =
                    (const ThufurDXResourceView *)next;
                next += resources;
                memcpy(snapshot->samplers, d->samplers,
                       sizeof(snapshot->samplers));
                snapshot->dispatch.samplers = snapshot->samplers;
            }
            if (constants) {
                memcpy(next, d->constants, constants);
                snapshot->dispatch.constants = (const float *)next;
                next += constants;
            }
            if (classes) {
                memcpy(next, d->classes.instances, classes);
                snapshot->dispatch.classes.instances =
                    (const uint32_t (*)[2])next;
            }
            if (d->root) {
                snapshot->root = *(const ThufurRootBlock *)d->root;
                snapshot->dispatch.root = &snapshot->root;
            }
            if (d->arguments) {
                [held addObject:(__bridge id)d->arguments];
            }
            if (d->count) {
                [held addObject:(__bridge id)d->count];
            }
            if (draw_queue_status(r, ^{
                  resident_worker(r, YES);
                  int status = dispatch_now(
                      opaque,
                      &((const DispatchSnapshot *)storage.bytes)->dispatch);
                  resident_worker(r, NO);
                  (void)held;
                  return status;
                })) {
                return 0;
            }
        }
    }
    return dispatch_now(opaque, d);
}

/* A dispatch joins the open run, or begins one when a D3D12 barrier is the
 * last thing the queue saw, so the barriers between them stay inside one
 * encoder: on an M5 a barrier between encoders or command buffers costs about
 * 15 µs of GPU time, a memory barrier inside one about 1.5. */
static id<MTLComputeCommandEncoder>
dispatch_encoder(MetalContext *r, id<MTLCommandBuffer> *command)
{
    if (r->chain && !r->encoding.clears.count) {
        /* A full chunk ends the run before its command buffer goes. */
        if (reserve_operation(r)) {
            return nil;
        }
        if (r->chain) {
            *command = r->encoding.command;
            return r->chain;
        }
    }
    BOOL lead = r->batch && r->afterBarrier && !r->encoding &&
                r->commits == r->barrierCommits &&
                r->orderValue == r->barrierOrder;
    *command = operation_command(r);
    if (!*command) {
        return nil;
    }
    if (lead && r->encoding.command == *command) {
        r->chain = [*command
            computeCommandEncoderWithDispatchType:MTLDispatchTypeConcurrent];
        r->chainOrder = r->orderValue;
        return r->chain;
    }
    return [*command computeCommandEncoder];
}

static int dispatch_now(void *opaque, const ThufurSM5Dispatch *d)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        MetalShader *shader = (__bridge MetalShader *)d->shader;
        /* A root-bound shader finds its bindings through the root block. */
        if (!shader->computeGroup[0] ||
            (!shader->rootBound &&
             (d->memory_count != shader->storageCount ||
              d->resource_count != shader->dxResourceCount))) {
            return -1;
        }
        if (shader->linkageSlots &&
            (d->classes.count != shader->linkageSlots ||
             !thufur_shader_structure_linkage(
                 shader->structure, d->classes.instances, d->classes.count))) {
            return -1;
        }
        for (unsigned i = 0; i < 3; i++) {
            if (d->groups[i] > 65535 ||
                (shader->interface.major == 4 && i == 2 && d->groups[i] > 1)) {
                return -1;
            }
        }
        @synchronized(context_lock(r)) {
            if (r->failed) {
                return -4;
            }
            NSMapTable<id<MTLResource>, NSNumber *> *usage =
                [NSMapTable strongToStrongObjectsMapTable];
            id<MTLBuffer> table = nil;
            NSUInteger tableOffset = 0;
            int result = sm5_memory_table(r, shader, d->memory, &table,
                                          &tableOffset, usage);
            if (result) {
                return result;
            }
            MetalDXTable *images = nil;
            if (shader->rootBound) {
                if (!d->root) {
                    return -1;
                }
                images = space_root_table(r, d->root);
                if (!images) {
                    return -3;
                }
            } else if (shader->dxResourceCount) {
                MetalDXBindings *bindings = dx_shader_bindings(
                    r, shader, d->resources, d->resource_count, d->samplers);
                if (!bindings) {
                    return -1;
                }
                result = dx_prepare_table(r, bindings, &images);
                if (result) {
                    return result;
                }
            }
            if (!d->arguments &&
                (!d->groups[0] || !d->groups[1] || !d->groups[2])) {
                return 0;
            }
            id<MTLComputePipelineState> pipeline =
                compute_pipeline(r, shader, @"thufur_compute");
            if (!pipeline) {
                return -4;
            }
            if ((uint64_t)shader->computeGroup[0] * shader->computeGroup[1] *
                    shader->computeGroup[2] >
                pipeline.maxTotalThreadsPerThreadgroup) {
                return -1;
            }
            MetalStreamBuffer *source =
                (__bridge MetalStreamBuffer *)d->arguments;
            MetalStreamBuffer *count = (__bridge MetalStreamBuffer *)d->count;
            id<MTLBuffer> arguments = nil;
            id<MTLComputePipelineState> prepare = nil;
            if (count &&
                (!source || d->count_offset % 4 ||
                 (uint64_t)d->count_offset + 4 > count.storage.length)) {
                return -1;
            }
            if (source) {
                if (d->argument_offset % 4 ||
                    (uint64_t)d->argument_offset + 12 > source.storage.length) {
                    return -1;
                }
                prepare = indirect_pipeline(r, @"thufur_dispatch_arguments");
                if (!prepare) {
                    return -4;
                }
                arguments =
                    working_buffer(r, 12, MTLResourceStorageModePrivate);
                if (!arguments) {
                    return -3;
                }
            }
            float constants[1024];
            pack_uniforms(shader, d->constants, d->constant_count, constants);
            id<MTLCommandBuffer> command = nil;
            id<MTLComputeCommandEncoder> encoder =
                dispatch_encoder(r, &command);
            profile_name(encoder, "compute");
            if (!encoder) {
                return -4;
            }
            if (source) {
                [encoder setComputePipelineState:prepare];
                [encoder setBuffer:source.storage
                            offset:d->argument_offset
                           atIndex:0];
                [encoder setBuffer:arguments offset:0 atIndex:1];
                uint32_t limit[] = {shader->interface.major == 4 ? 1 : 65535,
                                    d->count_index, count != nil};
                [encoder setBytes:limit length:sizeof(limit) atIndex:2];
                [encoder setBuffer:(count ?: source).storage
                            offset:count ? d->count_offset : 0
                           atIndex:3];
                [encoder dispatchThreads:MTLSizeMake(1, 1, 1)
                    threadsPerThreadgroup:MTLSizeMake(1, 1, 1)];
                [encoder memoryBarrierWithScope:MTLBarrierScopeBuffers];
            }
            [encoder setComputePipelineState:pipeline];
            if (shader->linkageSlots) {
                [encoder setBytes:d->classes.instances
                           length:d->classes.count * 8
                          atIndex:15];
            }
            if (shader->uniformCount) {
                [encoder setBytes:constants
                           length:shader->uniformCount * 16
                          atIndex:0];
            }
            if (shader->storageCount) {
                [encoder setBuffer:table offset:tableOffset atIndex:14];
            }
            if (shader->rootBound) {
                [encoder setBuffer:images.buffer
                            offset:images.bufferOffset
                           atIndex:14];
            }
            dx_compute_table(encoder, images, 9);
            for (id<MTLResource> buffer in usage.keyEnumerator) {
                [encoder
                    useResource:buffer
                          usage:[[usage objectForKey:buffer] unsignedIntValue]];
            }
            if (metal_encoder_status) {
                [encoder insertDebugSignpost:
                             [NSString stringWithFormat:@"dispatch cs %08lx",
                                                        (unsigned long)shader
                                                            .source.hash]];
            }
            if (arguments) {
                [encoder
                    dispatchThreadgroupsWithIndirectBuffer:arguments
                                      indirectBufferOffset:0
                                     threadsPerThreadgroup:
                                         MTLSizeMake(shader->computeGroup[0],
                                                     shader->computeGroup[1],
                                                     shader->computeGroup[2])];
            } else {
                [encoder
                     dispatchThreadgroups:MTLSizeMake(d->groups[0],
                                                      d->groups[1],
                                                      d->groups[2])
                    threadsPerThreadgroup:MTLSizeMake(shader->computeGroup[0],
                                                      shader->computeGroup[1],
                                                      shader->computeGroup[2])];
            }
            result = query_statistics_dispatch(r, encoder, arguments, d->groups,
                                               shader->computeGroup);
            if (encoder != r->chain) {
                [encoder endEncoding];
            }
            if (result) {
                return result;
            }
            return submit_batched(r, command);
        }
    }
}

static int device_fences(void *opaque)
{
    if (!opaque) {
        return 0;
    }
    if (@available(macOS 15.0, *)) {
        return 1;
    }
    return 0;
}

EXPORT const ThufurSVGA3DSM5 *thufur_svga3d_sm5(void)
{
    static const ThufurSVGA3DSM5 api = {sizeof(api),
                                        define_shader,
                                        release_shader,
                                        dispatch,
                                        sm5_counter_create,
                                        sm5_counter_release,
                                        sm5_counter_reset,
                                        sm5_counter_read,
                                        sm5_counter_copy,
                                        device_fences,
                                        sm5_graphics_plan,
                                        sm5_graphics_bindings,
                                        sm5_graphics_release,
                                        sm5_image_bindings,
                                        sm5_tessellation_bindings,
                                        sm5_indirect_draw};
    return &api;
}
