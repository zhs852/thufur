#include "internal.h"

/* One entry point of a shader's source, compiled for one set of constants.
 * The source carries every entry point a stage can draw with and every
 * helper any of them may call, and compiling all of it for each shader was
 * most of a cold load: a library compiles from its entry point's part alone.
 * Its constants are macros, not function constants: specializing a function
 * optimized the whole program a second time, which cost as much as the
 * library itself and up to fifteen seconds for the largest D3D12 shaders. */
@interface MetalEntry : NSObject {
  @public
    dispatch_group_t done;
    id<MTLFunction> function;
    NSError *error;
}
@property(nonatomic, weak) NSOperation *operation;
/* Whether the cache knows a draw asked for it. */
@property(nonatomic) BOOL drawn;
@end
@implementation MetalEntry
@end

static MTLCompileOptions *shader_compile_options(MetalShader *shader)
{
    MTLCompileOptions *options = compile_options();
    if (shader->fragmentStage) {
        /* A fragment has no position to keep invariant between passes, and
         * relaxed math keeps infinities and NaNs while letting the compiler
         * contract and reassociate: fragments are most of a frame's GPU
         * time. */
        if (@available(macOS 15.0, *)) {
            options.mathMode = MTLMathModeRelaxed;
        }
    } else {
        options.preserveInvariance = YES;
    }
    if (shader->coherentMemory) {
        if (@available(macOS 15.0, *)) {
            options.languageVersion = MTLLanguageVersion3_2;
        } else {
            fprintf(
                stderr,
                "thufur_metal shader_rejected=device_fences_require_macos_15\n");
            return nil;
        }
    }
    return options;
}

enum { SIZE_OPTIMIZED_BYTES = 300000 };

static NSString *entry_key(NSString *entry, unsigned variant,
                           uint64_t constants)
{
    return [NSString stringWithFormat:@"%@/%u/%llx", entry, variant, constants];
}

/* An entry point and the block that compiles it. The block owns immutable
 * inputs and touches no rendering or context state, so it runs on any
 * thread. */
static MetalEntry *entry_begin(MetalContext *r, MetalShader *s, NSString *entry,
                               unsigned variant, uint64_t constants,
                               BOOL prefetched, dispatch_block_t *compile)
{
    MTLCompileOptions *options = shader_compile_options(s);
    if (!options) {
        return nil;
    }
    NSMutableDictionary<NSString *, NSObject *> *macros =
        [NSMutableDictionary dictionary];
    macros[@"THUFUR_PROGRAMMABLE_BLEND"] = @(programmable_blending(r->device));
    if (variant & MetalEntrySupersample) {
        macros[@"THUFUR_SUPERSAMPLE"] = @1;
    }
    if (variant & MetalEntryPrimitive) {
        macros[@"THUFUR_GS_PRIMITIVE"] = @1;
    }
    /* Bit i is constant i. */
    for (unsigned i = 0; i < 64; i++) {
        macros[[NSString stringWithFormat:@"THUFUR_CONSTANT_%u", i]] =
            constants >> i & 1 ? @"true" : @"false";
    }
    options.preprocessorMacros = macros;
    MetalEntry *compiled = [MetalEntry new];
    compiled->done = dispatch_group_create();
    dispatch_group_enter(compiled->done);
    id<MTLDevice> device = r->device;
    NSString *whole = s.source;
    BOOL profile = r->profile;
    *compile = ^{
      @autoreleasepool {
          uint64_t began = profile ? now_ns() : 0;
          char *part =
              thufur_shader_metal_entry(whole.UTF8String, entry.UTF8String);
          NSString *source = part ? @(part) : nil;
          thufur_shader_metal_release(part);
          NSError *error = nil;
          /* LLVM's loop passes take superlinear time over a DXIL shader's
           * loops, which enclose most of its lines: optimizing a library
           * this large for size compiles it in a fraction of the time. */
          MTLCompileOptions *used = options;
          if (source.length > SIZE_OPTIMIZED_BYTES ||
              variant & MetalEntryPlain) {
              used = [options copy];
              used.optimizationLevel = MTLLibraryOptimizationLevelSize;
          }
          if (variant & MetalEntryPlain) {
              if (@available(macOS 15.0, *)) {
                  used.mathMode = MTLMathModeSafe;
              }
          }
          id<MTLLibrary> library = nil;
          /* A crash of the compiler service fails every request it held,
           * so a library that failed beside another's crash compiles again. */
          for (int attempt = 0; source && !library && attempt < 2; attempt++) {
              error = nil;
              library = [device newLibraryWithSource:source
                                             options:used
                                               error:&error];
          }
          compiled->function = [library newFunctionWithName:entry];
          compiled->error = error;
          if (profile) {
              fprintf(stderr,
                      "thufur_metal entry name=%s variant=%u constants=%llx "
                      "prefetched=%d bytes=%lu whole=%lu library_us=%llu\n",
                      entry.UTF8String, variant, constants, prefetched,
                      (unsigned long)source.length, (unsigned long)whole.length,
                      (now_ns() - began) / 1000);
          }
          dispatch_group_leave(compiled->done);
      }
    };
    return compiled;
}

static void compute_start(MetalContext *r, MetalShader *shader, NSString *name,
                          BOOL needed);

/* Compiles ahead what a draw will ask of a newly defined shader: the entry
 * points and constants an earlier process drew its source with, while the
 * guest is still loading, instead of at each first draw. A source that never
 * drew gets the one pixel entry point its outputs suggest, under the
 * constants most sources drew it with, while the queue is short: a game
 * defines many times the shaders it draws with, and compiling for all of
 * them competed with it. */
static void prefetch_entries(MetalContext *r, MetalShader *s)
{
    /* A compute shader has one pipeline, which a batch that dispatches it
     * waits for: defined during a load, it builds before the first dispatch
     * holds a frame up. */
    if (s->computeGroup[0]) {
        compute_start(r, s, @"thufur_compute", NO);
        return;
    }
    NSMutableArray<NSString *> *wanted = [NSMutableArray array];
    for (NSString *record in pipeline_cache_drawn(r, s.source)) {
        /* An entry point, its variant and its constants. */
        if ([record componentsSeparatedByString:@"/"].count == 3) {
            [wanted addObject:record];
        }
    }
    BOOL guessed = !wanted.count;
    if (guessed) {
        if (!s->fragmentStage || r->shaderQueue.operationCount >= 16) {
            return;
        }
        /* One float target takes the plain entry point, with or without
         * blending; only a shader that writes several targets draws typed. */
        NSString *entry =
            [(s->colorMask & ~1u ? @"thufur_ps_typed" : @"thufur_ps")
                stringByAppendingString:s->depthOutput ? @"_depth" : @""];
        NSString *usual =
            pipeline_cache_usual(r, [entry stringByAppendingString:@"/0"]);
        /* Typed constants name the targets, which only a draw knows. */
        if (usual || !(s->colorMask & ~1u)) {
            [wanted addObject:usual ?: entry_key(entry, 0, 0)];
        }
    }
    @synchronized(s.entries) {
        for (NSString *key in wanted) {
            if (s.entries[key]) {
                continue;
            }
            NSArray<NSString *> *parts = [key componentsSeparatedByString:@"/"];
            dispatch_block_t compile = nil;
            MetalEntry *begun = entry_begin(
                r, s, parts[0], (unsigned)parts[1].intValue,
                strtoull(parts[2].UTF8String, NULL, 16), YES, &compile);
            if (begun) {
                /* A record says a draw asked for it. */
                begun.drawn = !guessed;
                NSBlockOperation *operation =
                    [NSBlockOperation blockOperationWithBlock:compile];
                operation.queuePriority = guessed
                                              ? NSOperationQueuePriorityLow
                                              : NSOperationQueuePriorityNormal;
                operation.qualityOfService =
                    guessed ? NSQualityOfServiceUtility
                            : NSQualityOfServiceUserInitiated;
                begun.operation = operation;
                s.entries[key] = begun;
                [r->shaderQueue addOperation:operation];
            }
        }
    }
}

/* Draws and pipeline builds ask from their own threads. */
id<MTLFunction> shader_function(MetalContext *r, MetalShader *s,
                                NSString *entry, unsigned variant,
                                uint64_t constants)
{
    if (s.library) {
        return [s.library newFunctionWithName:entry];
    }
    NSString *key = entry_key(entry, variant, constants);
    MetalEntry *found = nil;
    dispatch_block_t compile = nil;
    @synchronized(s.entries) {
        found = s.entries[key];
        if (!found) {
            found = entry_begin(r, s, entry, variant, constants, NO, &compile);
            s.entries[key] = found;
        }
    }
    if (!found) {
        return nil;
    }
    if (compile) {
        compile();
    } else if (dispatch_group_wait(found->done, DISPATCH_TIME_NOW)) {
        /* It waits for its prefetched job after those running. */
        found.operation.queuePriority = NSOperationQueuePriorityVeryHigh;
        found.operation.qualityOfService = NSQualityOfServiceUserInitiated;
        dispatch_group_wait(found->done, DISPATCH_TIME_FOREVER);
    }
    BOOL recorded = YES;
    @synchronized(found) {
        if (found->error) {
            metal_report(THUFUR_REPORT_ERROR,
                         found->error.description.UTF8String,
                         "Compiling shader function %s failed", key.UTF8String);
            found->error = nil;
        }
        recorded = found.drawn || !found->function;
        found.drawn = YES;
    }
    if (!recorded) {
        pipeline_cache_note_drawn(r, s.source, key);
    }
    return found->function;
}

/* Translates bytecode into a shader that names no backend state: it runs
 * outside the context lock. */
static MetalShader *translate_shader(const unsigned char *tokens, size_t bytes,
                                     uint32_t stage, uint32_t types,
                                     uint32_t rasterStream)
{
    BOOL legacy = stage && tokens && bytes >= 4 && tokens[1] == 1;
    BOOL specialize = legacy || types != UINT32_MAX;
    NSMutableData *lowered =
        specialize ? [NSMutableData dataWithLength:THUFUR_SHADER_INPUT_BYTES]
                   : nil;
    size_t loweredBytes =
        specialize && !lowered ? 0
        : specialize
            ? thufur_shader_samplers(tokens, bytes, stage, types,
                                     lowered.mutableBytes, lowered.length)
            : bytes;
    if (!loweredBytes) {
        return nil;
    }
    ThufurShaderInfo info;
    char *generated =
        thufur_shader_metal_stream(specialize ? lowered.bytes : tokens,
                                   loweredBytes, stage, rasterStream, &info);
    NSString *source =
        generated ? [[NSString alloc] initWithUTF8String:generated] : nil;
    thufur_shader_metal_release(generated);
    if (!source) {
        char detail[48];
        snprintf(detail, sizeof(detail), "stage %u, %zu bytes", stage, bytes);
        metal_report(THUFUR_REPORT_ERROR, detail,
                     "Translating a shader to Metal failed");
        return nil;
    }
    MetalShader *s = [MetalShader new];
    s.source = source;
    s->uniformCount = info.uniform_count;
    memcpy(s->spillRegisters, info.spill_registers, sizeof(s->spillRegisters));
    s->samplerMask = info.sampler_mask;
    s->rawSamplers = info.raw_samplers;
    s->samplerTypes = info.sampler_types;
    s->samplerReturns = info.sampler_returns;
    s->rootBound = info.root_bound;
    s->dxResourceCount = info.dx_resource_count;
    memcpy(s->dxResources, info.dx_resources, sizeof(s->dxResources));
    memcpy(s->dxResourceIndices, info.dx_resource_indices,
           sizeof(s->dxResourceIndices));
    s->booleanMask = info.boolean_mask;
    s->integerMask = info.integer_mask;
    s->declaredTypes = info.sampler_types;
    if (s->integerMask || s->samplerMask ||
        (stage == 2 && info.geometry_streams != 1)) {
        s.tokens = [NSData dataWithBytes:tokens length:bytes];
        if (!s.tokens) {
            return nil;
        }
    }
    s->linkageSlots = info.linkage_slots;
    s->indexedShapes = info.indexed_shapes;
    s->geometryStreams = info.geometry_streams;
    s->outputStride = info.output_stride;
    s->tessellation = info.tessellation;
    s->interface = info.interface;
    s->inputInterface = info.inputs;
    s->primitiveOutput = info.primitive_output;
    s->layerOutput = info.layer_output;
    s->viewportOutput = info.viewport_output;
    if (stage == 3 || s->linkageSlots) {
        s->structure = thufur_shader_structure_create(
            specialize ? lowered.bytes : tokens, loweredBytes, stage);
        if (!s->structure) {
            return nil;
        }
    }
    if (stage == 1) {
        s->fragmentStage = YES;
        uint32_t profile = thufur_shader_pixel_profile(tokens, bytes);
        s->depthOutput = !!(profile & THUFUR_PIXEL_OUTPUT_DEPTH);
        s->earlyDepthStencil = !!(profile & THUFUR_PIXEL_EARLY_DEPTH_STENCIL);
        s->discards = !!(profile & THUFUR_PIXEL_DISCARD);
        s->colorOutput = !(profile & THUFUR_PIXEL_NO_OUTPUT_COLOR);
        s->conditionalColor = !!(profile & THUFUR_PIXEL_CONDITIONAL_COLOR);
        s->colorMask = (profile >> THUFUR_PIXEL_COLOR_MASK_SHIFT) & 255;
    }
    for (unsigned i = 0; i < info.uniform_count; i++) {
        s->uniformSource[i] = info.uniform_source[i];
        if (!(info.uniform_source[i] & (1u << 31))) {
            s->uniformLimit = MAX(s->uniformLimit, info.uniform_source[i] + 1);
        }
    }
    memcpy(s->literalValues, info.literal_values, sizeof(s->literalValues));
    memcpy(s->computeGroup, info.compute_group, sizeof(s->computeGroup));
    s->storageCount = info.storage_count;
    s->coherentMemory = info.coherent_memory;
    memcpy(s->storage, info.storage, sizeof(s->storage));
    if (stage == 0 || stage == 2 || stage == 4) {
        memcpy(s->geometry, info.geometry, sizeof(info.geometry));
        s->geometry[3] = info.geometry_instances;
        s->attributeCount = info.attribute_count;
        s->outputBytes = info.output_bytes;
        s->pointPosition = info.point_position;
        s->pointSize = info.point_size;
        s->positionRegister = info.position_register;
        memcpy(s->distanceRegisters, info.distance_registers,
               sizeof(s->distanceRegisters));
        s->cullDistances = info.cull_distances;
        memcpy(s->colorOffsets, info.color_offsets, sizeof(s->colorOffsets));
        memcpy(s->coordinateOffsets, info.coordinate_offsets,
               sizeof(s->coordinateOffsets));
        if (s->interface.major < 4) {
            s.descriptor = [MTLVertexDescriptor vertexDescriptor];
        }
        for (unsigned i = 0; i < info.attribute_count; i++) {
            unsigned reg = info.registers[i];
            s->slots[i] = info.slots[i];
            s->registers[i] = reg;
            if (s.descriptor) {
                s.descriptor.attributes[reg].format = MTLVertexFormatFloat4;
                s.descriptor.attributes[reg].bufferIndex = 1;
                s.descriptor.attributes[reg].offset = i * 16;
            }
        }
        s.descriptor.layouts[1].stride = info.attribute_count * 16;
    }
    return s;
}

/* Shares a translated shader's functions with an earlier one of the same
 * source, else starts their compilation; under the context lock. */
static MetalShader *register_shader(MetalContext *r, MetalShader *s,
                                    uint32_t stage)
{
    if (!s) {
        return nil;
    }
    NSString *source = s.source;
    MetalShader *cached = [r->shaderCache objectForKey:source];
    if (cached) {
        s.entries = cached.entries;
        s.source = cached.source;
        s.transform = cached.transform;
        s.cull = cached.cull;
        return s;
    }
    s.entries = [NSMutableDictionary dictionary];
    [r->shaderCache setObject:s forKey:source];
    if (s->interface.major >= 4) {
        prefetch_entries(r, s);
        return s;
    }
    /* A legacy definition answers for its source. */
    return shader_function(r, s, stage == 1 ? @"thufur_ps" : @"thufur_direct",
                           0, 0)
               ? s
               : nil;
}

static MetalShader *compile_shader(MetalContext *r, const unsigned char *tokens,
                                   size_t bytes, uint32_t stage, uint32_t types,
                                   uint32_t rasterStream)
{
    return register_shader(
        r, translate_shader(tokens, bytes, stage, types, rasterStream), stage);
}

/* Compile admission's compute pipeline only when geometry needs it. Cold
 * pipelines use the existing draw worker before any render target writes. */
int shader_transform(MetalContext *r, MetalShader *s)
{
    if (s.transform && !r->preparing && !r->selectedPreparation) {
        return 0;
    }
    if (r->preparing) {
        /* A preparation starts the builds and keeps nothing. */
        return compute_pipeline(r, s, @"thufur_transform") &&
                       (!s->cullDistances ||
                        compute_pipeline(r, s, @"thufur_cull"))
                   ? 0
                   : -4;
    }
    s.transform = compute_pipeline(r, s, @"thufur_transform");
    if (!s.transform) {
        return -4;
    }
    if (s->cullDistances) {
        s.cull = compute_pipeline(r, s, @"thufur_cull");
        if (!s.cull) {
            return -4;
        }
    }
    return 0;
}

static NSData *definition_key(uint32_t stage, uint32_t types,
                              const unsigned char *tokens, size_t bytes)
{
    if (!tokens || bytes < 4 || bytes > UINT32_MAX - 8) {
        return nil;
    }
    uint32_t header[] = {stage, types};
    NSMutableData *key = [NSMutableData dataWithLength:bytes + sizeof(header)];
    if (key) {
        memcpy(key.mutableBytes, header, sizeof(header));
        memcpy((unsigned char *)key.mutableBytes + sizeof(header), tokens,
               bytes);
    }
    return key;
}

static MetalShader *definition_shader(MetalContext *r, NSData *key,
                                      uint32_t stage)
{
    MetalShader *s = [r->shaderDefinitions objectForKey:key];
    if (!s) {
        const uint32_t *header = key.bytes;
        s = compile_shader(r, (const unsigned char *)key.bytes + 8,
                           key.length - 8, stage, header[1], 0);
        if (s) {
            s.definition = key;
            /* Each sampler variant retains its metadata and lazy pipelines. */
            [r->shaderDefinitions setObject:s forKey:key];
        }
    }
    return s;
}

MetalShader *shader_definition(MetalContext *r, NSData *key)
{
    if (key.length < 12 || key.length > UINT32_MAX) {
        return nil;
    }
    const uint32_t *header = key.bytes;
    if (header[0] < 3) {
        for (unsigned slot = 0; slot < SHADER_SLOTS; slot++) {
            MetalShader *existing = r->shaders[header[0]][slot];
            if ([existing.definition isEqualToData:key]) {
                return existing;
            }
        }
    }
    return header[0] <= 5 ? definition_shader(r, key, header[0]) : nil;
}

MetalShader *shader_samplers(MetalContext *r, uint32_t slot, uint32_t stage,
                             uint32_t types)
{
    MetalShader *old = r->shaders[stage][slot];
    if (old->samplerTypes == types) {
        return old;
    }
    NSData *key =
        definition_key(stage, types, old.tokens.bytes, old.tokens.length);
    if (!key) {
        return nil;
    }
    MetalShader *s = [r->shaderDefinitions objectForKey:key];
    if (!s) {
        if (defer_draw(r)) {
            return nil;
        }
        s = definition_shader(r, key, stage);
    }
    if (!s || retire_pending(r, NO)) {
        return nil;
    }
    flush_render(r);
    s->declaredTypes = old->declaredTypes;
    r->shaders[stage][slot] = s;
    return s;
}

static int install_shader(MetalContext *r, MetalShader *s, uint32_t slot,
                          uint32_t stage)
{
    if (!s) {
        return -1;
    }
    flush_render(r);
    if (retire_pending(r, NO)) {
        return -4;
    }
    r->shaders[stage][slot] = s;
    return 0;
}

int shader_define(void *opaque, uint32_t slot, uint32_t stage,
                  const unsigned char *tokens, size_t bytes)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        if (!r || slot >= SHADER_SLOTS || stage > 2) {
            return -1;
        }
        NSData *key = definition_key(stage, UINT32_MAX, tokens, bytes);
        if (!key) {
            return -1;
        }
        @synchronized(context_lock(r)) {
            if (r->failed) {
                return -4;
            }
            return install_shader(r, definition_shader(r, key, stage), slot,
                                  stage);
        }
    }
}

int shader_prefetch(void *opaque, uint32_t stage, const unsigned char *tokens,
                    size_t bytes, void (*notify)(void *), void *user)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        if (!r || stage > 2) {
            return -1;
        }
        NSData *key = definition_key(stage, UINT32_MAX, tokens, bytes);
        if (!key) {
            return -1;
        }
        @synchronized(context_lock(r)) {
            if (r->failed) {
                return -4;
            }
            if ([r->shaderDefinitions objectForKey:key] ||
                [r->definitionsFailed containsObject:key]) {
                return 0;
            }
            if ([r->definitionsTranslating containsObject:key]) {
                return 1;
            }
            [r->definitionsTranslating addObject:key];
        }
        [r->definitionQueue addOperationWithBlock:^{
          @autoreleasepool {
              MetalShader *s =
                  translate_shader((const unsigned char *)key.bytes + 8,
                                   key.length - 8, stage, UINT32_MAX, 0);
              @synchronized(context_lock(r)) {
                  [r->definitionsTranslating removeObject:key];
                  if (![r->shaderDefinitions objectForKey:key]) {
                      s = register_shader(r, s, stage);
                      if (s) {
                          s.definition = key;
                          [r->shaderDefinitions setObject:s forKey:key];
                      } else {
                          [r->definitionsFailed addObject:key];
                      }
                  }
              }
              if (notify) {
                  notify(user);
              }
          }
        }];
        return 1;
    }
}

int shader_acquire(void *opaque, uint32_t slot, uint32_t stage,
                   const unsigned char *tokens, size_t bytes,
                   void (*notify)(void *), void *user,
                   MetalShader *__strong *output)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        if (!r || !output) {
            return -1;
        }
        NSData *key = definition_key(stage, UINT32_MAX, tokens, bytes);
        if (!key) {
            return -1;
        }
        if (!notify) {
            @synchronized(context_lock(r)) {
                *output = r->failed ? nil : definition_shader(r, key, stage);
                return *output ? 0 : -1;
            }
        }
        MetalJob *job = r.job;
        if (job) {
            if (!job->definition) {
                return -4;
            }
            if (dispatch_group_wait(job->done, DISPATCH_TIME_NOW)) {
                return 1;
            }
            r.job = nil;
            /* Revalidate guest-backed bytecode before committing a slot. */
            if (job->slot != slot || ![job->definition isEqualToData:key]) {
                return -1;
            }
            @synchronized(context_lock(r)) {
                *output = job->shader;
                return job->result;
            }
        }
        @synchronized(context_lock(r)) {
            if (r->failed) {
                return -4;
            }
            MetalShader *cached = [r->shaderDefinitions objectForKey:key];
            if (cached) {
                *output = cached;
                return 0;
            }
            job = [MetalJob new];
            job->done = dispatch_group_create();
            job->definition = key;
            job->slot = slot;
            r.job = job;
            dispatch_group_async(job->done, r->workQueue, ^{
              @autoreleasepool {
                  @synchronized(context_lock(r)) {
                      uint64_t started = r->profile ? now_ns() : 0;
                      uint64_t cpu = r->profile ? thread_ns() : 0;
                      job->shader = definition_shader(r, key, stage);
                      job->result = job->shader ? 0 : -1;
                      if (r->profile) {
                          uint64_t elapsed = now_ns() - started;
                          uint64_t used = thread_ns() - cpu;
                          fprintf(
                              stderr,
                              "thufur_metal shader start_ns=%llu elapsed_ns=%llu cpu_ns=%llu stage=%u slot=%u result=%d\n",
                              started, elapsed, used, stage, slot, job->result);
                      }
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
int shader_submit(void *opaque, uint32_t slot, uint32_t stage,
                  const unsigned char *tokens, size_t bytes,
                  void (*notify)(void *), void *user)
{
    if (slot >= SHADER_SLOTS || stage > 2 || !notify) {
        return -1;
    }
    @autoreleasepool {
        MetalShader *shader = nil;
        int result = shader_acquire(opaque, slot, stage, tokens, bytes, notify,
                                    user, &shader);
        if (result) {
            return result;
        }
        MetalContext *r = (__bridge MetalContext *)opaque;
        @synchronized(context_lock(r)) {
            return install_shader(r, shader, slot, stage);
        }
    }
}
int shader_destroy(void *opaque, uint32_t slot, uint32_t stage)
{
    MetalContext *r = (__bridge MetalContext *)opaque;
    if (!r || slot >= SHADER_SLOTS || stage > 2) {
        return -1;
    }
    @synchronized(context_lock(r)) {
        flush_render(r);
        if (retire_pending(r, NO)) {
            return -4;
        }
        // The bounded pipeline LRU owns immutable libraries, independent of
        // slots.
        r->shaders[stage][slot] = nil;
        return 0;
    }
}
void pack_uniforms(MetalShader *s, const float *values, unsigned count,
                   float packed[1024])
{
    thufur_shader_pack_constants(s->uniformSource, s->uniformCount, values,
                                 count, s->literalValues, packed);
}

/* What a compute pipeline is while a preparation's build of it runs. Its
 * callers only test it, so nothing encodes with it. */
static id<MTLComputePipelineState> compute_building(void)
{
    return (id<MTLComputePipelineState>)(id)NSNull.null;
}

/* A shader's compute pipeline, after any build of it a preparation started.
 * A draw's probe hands the wait to a job, and a queued draw says it waits,
 * so the device thread never holds the adapter across a compile: a queued
 * draw that waited unseen held every guest register access for seconds. */
static id<MTLComputePipelineState>
compute_built(MetalContext *r, MetalShader *shader, NSString *name)
{
    MetalPipeline *build = nil;
    @synchronized(shader) {
        build = shader.computeBuilds[name];
    }
    if (build && dispatch_group_wait(build->built, DISPATCH_TIME_NOW)) {
        if (defer_draw(r)) {
            return nil;
        }
        dispatch_group_wait(build->built, DISPATCH_TIME_FOREVER);
    }
    @synchronized(shader) {
        return shader.computes[name];
    }
}

/* Starts building a compute pipeline a preparation needs, beside the others,
 * so that whatever waits for the preparation's builds waits for it: a
 * compile inside the preparation held the render node, and a preemption
 * waited for it until Windows reset the engine. */
static void compute_start(MetalContext *r, MetalShader *shader, NSString *name,
                          BOOL needed)
{
    MetalPipeline *build = nil;
    BOOL started = NO;
    @synchronized(shader) {
        build = shader.computeBuilds[name];
        /* A definition's build yields to needed ones until one needs it. */
        if (needed && build.operation) {
            build.operation.queuePriority = NSOperationQueuePriorityNormal;
            build.operation = nil;
        }
        if (!build && !shader.computes[name]) {
            build = [MetalPipeline new];
            build->built = dispatch_group_create();
            build->compute = YES;
            dispatch_group_enter(build->built);
            if (!shader.computeBuilds) {
                shader.computeBuilds = [NSMutableDictionary dictionary];
            }
            shader.computeBuilds[name] = build;
            started = YES;
        }
    }
    if (started) {
        NSBlockOperation *operation =
            [NSBlockOperation blockOperationWithBlock:^{
              @autoreleasepool {
                  id<MTLFunction> function =
                      shader_function(r, shader, name, 0, 0);
                  NSError *error = nil;
                  id<MTLComputePipelineState> state =
                      function ? compute_state(r, function, &error) : nil;
                  if (!state) {
                      fprintf(
                          stderr,
                          "thufur_metal compute_error function=%s detail=%s\n",
                          name.UTF8String, error.description.UTF8String);
                  }
                  @synchronized(shader) {
                      if (state) {
                          if (!shader.computes) {
                              shader.computes =
                                  [NSMutableDictionary dictionary];
                          }
                          shader.computes[name] = state;
                      }
                      [shader.computeBuilds removeObjectForKey:name];
                      build.operation = nil;
                  }
                  dispatch_group_leave(build->built);
              }
            }];
        if (!needed) {
            operation.queuePriority = NSOperationQueuePriorityLow;
            @synchronized(shader) {
                build.operation = operation;
            }
        }
        [r->computeQueue addOperation:operation];
    }
    if (needed && build &&
        dispatch_group_wait(build->built, DISPATCH_TIME_NOW)) {
        [r->building addObject:build];
    }
}

id<MTLComputePipelineState>
compute_pipeline(MetalContext *r, MetalShader *shader, NSString *name)
{
    NSArray *key = shader.definition ? @[ shader.source, name ] : nil;
    if (r->selectedPreparation && key) {
        MetalPreparedCompute *prepared = r->selectedPreparation.computes[key];
        if (!prepared) {
            metal_report(THUFUR_REPORT_ERROR, NULL,
                         "Compute function %s was not prepared",
                         name.UTF8String);
        }
        return prepared.state
                   ?: (prepared ? compute_built(r, shader, name) : nil);
    }
    if (r->preparing && key) {
        /* A preparation never waits for a build: it starts one, or registers
         * one already running, with the builds its batch or driver waits
         * for. */
        id<MTLComputePipelineState> built = nil;
        @synchronized(shader) {
            built = shader.computes[name];
        }
        if (!built) {
            compute_start(r, shader, name, YES);
        }
        MetalPreparedCompute *entry = [MetalPreparedCompute new];
        entry.shader = shader;
        entry.name = name;
        entry.state = built;
        r->preparing.computes[key] = entry;
        return built ?: compute_building();
    }
    id<MTLComputePipelineState> state = compute_built(r, shader, name);
    if (!state && !defer_draw(r)) {
        id<MTLFunction> function = shader_function(r, shader, name, 0, 0);
        NSError *error = nil;
        state = function ? compute_state(r, function, &error) : nil;
        if (!state) {
            metal_report(THUFUR_REPORT_ERROR, error.description.UTF8String,
                         "Building compute function %s failed",
                         name.UTF8String);
        } else {
            @synchronized(shader) {
                if (!shader.computes) {
                    shader.computes = [NSMutableDictionary dictionary];
                }
                shader.computes[name] = state;
            }
        }
    }
    return state;
}

MetalShader *shader_geometry_stream(MetalContext *r, MetalShader *shader,
                                    uint32_t stream)
{
    if (!shader || !stream) {
        return shader;
    }
    if (stream >= 4 || !(shader->geometryStreams & (1u << stream)) ||
        !shader.tokens) {
        return nil;
    }
    MetalShader *variant = shader.geometryVariants[@(stream)];
    if (!variant) {
        variant = compile_shader(r, shader.tokens.bytes, shader.tokens.length,
                                 2, UINT32_MAX, stream);
        if (variant) {
            variant.definition = shader.definition;
            variant->rasterStream = stream;
            if (!shader.geometryVariants) {
                shader.geometryVariants = [NSMutableDictionary dictionary];
            }
            shader.geometryVariants[@(stream)] = variant;
        }
    }
    return variant;
}
