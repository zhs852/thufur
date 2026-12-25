#include "internal.h"
#include "thufur/pixels.h"

MetalPipeline *pipeline(MetalContext *r, MetalShader *vs, MetalShader *ps,
                        const uint32_t *blend, BOOL alpha,
                        MTLPixelFormat colorFormat, uint32_t componentType,
                        MetalSurface *depth, uint32_t retained,
                        uint32_t blendMode, BOOL flat, BOOL generatedDepth,
                        uint32_t samples, const MetalTargets *targets,
                        BOOL supersample, uint32_t primitiveWidth)
{
    MetalPipelineRecipe recipe = {
        .alpha = alpha,
        .colorFormat = (uint32_t)colorFormat,
        .componentType = componentType,
        .depthFormat = (uint32_t)depth.depthTexture.pixelFormat,
        .stencilFormat = depth.stencilTexture ? MTLPixelFormatStencil8 : 0,
        .depth32 = depth.format == 7,
        .retained = retained,
        .blendMode = blendMode,
        .flat = flat,
        .generatedDepth = generatedDepth,
        .samples = samples,
        .targets = targets != NULL,
        .supersample = supersample,
        .primitiveWidth = primitiveWidth,
        .statistics = !!r->statisticsSelected && r->statisticsPixel,
        .masked = r->fragmentMasked,
    };
    memcpy(recipe.blend, blend, sizeof(recipe.blend));
    for (unsigned i = 0; targets && i < THUFUR_COLOR_TARGETS; i++) {
        recipe.targetFormats[i] = targets->views[i].texture.pixelFormat;
        recipe.targetMasks[i] = targets->masks[i];
    }
    return pipeline_recipe(r, vs, ps, &recipe);
}

/* What a pipeline's identity and its descriptor both read off a recipe. */
typedef struct {
    BOOL earlyReplay, depthOutput;
    unsigned variant;
} PipelineShape;

static PipelineShape pipeline_shape(MetalShader *vs, MetalShader *ps,
                                    const MetalPipelineRecipe *recipe)
{
    MTLPixelFormat depthFormat = recipe->depthFormat;
    if (vs->primitiveOutput && !ps->primitiveArgument) {
        /* Searching the source at every draw cost more than the lookup. */
        ps->primitiveArgument =
            [ps.source containsString:@"THUFUR_PRIMITIVE_ARGUMENT"] ? 1 : 2;
    }
    return (PipelineShape){
        .earlyReplay = ps->earlyDepthStencil && recipe->blendMode == 2 &&
                       depthFormat != MTLPixelFormatInvalid &&
                       (recipe->samples > 1 || recipe->generatedDepth),
        .depthOutput = (depthFormat == MTLPixelFormatDepth16Unorm ||
                        depthFormat == MTLPixelFormatDepth32Float) &&
                       (ps->depthOutput || recipe->generatedDepth),
        /* The macros the pixel entry point compiles under. */
        .variant = (recipe->supersample ? MetalEntrySupersample : 0) |
                   (vs->primitiveOutput && ps->primitiveArgument == 1
                        ? MetalEntryPrimitive
                        : 0),
    };
}

/* Compiles a pipeline: its two functions, each from its entry point's
 * library, then its state. It reads nothing a draw can change, so it runs
 * beside the frontend and beside other pipelines. */
static id<MTLRenderPipelineState>
pipeline_build(MetalContext *r, MetalShader *vs, MetalShader *ps,
               const MetalPipelineRecipe *recipe)
{
    const uint32_t *blend = recipe->blend;
    BOOL alpha = recipe->alpha, flat = recipe->flat;
    MTLPixelFormat colorFormat = recipe->colorFormat;
    uint32_t componentType = recipe->componentType, retained = recipe->retained,
             blendMode = recipe->blendMode, samples = recipe->samples,
             primitiveWidth = recipe->primitiveWidth;
    MTLPixelFormat depthFormat = recipe->depthFormat;
    MTLPixelFormat stencilFormat = recipe->stencilFormat;
    PipelineShape shape = pipeline_shape(vs, ps, recipe);
    BOOL earlyReplay = shape.earlyReplay, depthOutput = shape.depthOutput;
    unsigned variant = shape.variant;
    MTLRenderPipelineDescriptor *p = [MTLRenderPipelineDescriptor new];
    p.inputPrimitiveTopology =
        primitiveWidth == 1   ? MTLPrimitiveTopologyClassPoint
        : primitiveWidth == 2 ? MTLPrimitiveTopologyClassLine
        : primitiveWidth == 3 ? MTLPrimitiveTopologyClassTriangle
                              : MTLPrimitiveTopologyClassUnspecified;
    p.rasterSampleCount = samples;
    NSString *vertexEntry = retained == 2 ? @"thufur_pulled"
                            : flat        ? @"thufur_retained_flat"
                            : retained    ? @"thufur_retained"
                                          : @"thufur_direct";
    uint64_t began = r->profile ? clock_gettime_nsec_np(CLOCK_UPTIME_RAW) : 0;
    p.vertexFunction = shader_function(r, vs, vertexEntry, 0, 0);
    if (!p.vertexFunction) {
        return nil;
    }
    if (!retained) {
        p.vertexDescriptor = vs.descriptor;
    }
    NSString *entry = colorFormat == MTLPixelFormatInvalid
                          ? (depthFormat == MTLPixelFormatInvalid &&
                                     stencilFormat == MTLPixelFormatInvalid
                                 ? @"thufur_ps_uav_only"
                                 : @"thufur_ps_depth_only")
                      : blendMode == 2 ? @"thufur_ps_capture"
                      : !blendMode && thufur_blend_dual_source(blend)
                          ? @"thufur_ps_dual"
                          : @"thufur_ps";
    if (componentType && blendMode != 2 && blendMode < 6) {
        entry = [entry
            stringByAppendingString:componentType == 1 ? @"_uint" : @"_int"];
    }
    if (blendMode == 3) {
        entry = @"thufur_ps_early";
    }
    if (blendMode == 5) {
        entry = @"thufur_ps_uav_only_split";
    }
    if (blendMode == 6) {
        entry = @"thufur_ps_capture_split";
    }
    if (blendMode == 7) {
        entry = @"thufur_ps_logic_split";
    }
    if (!earlyReplay && recipe->depth32) {
        entry = [entry stringByAppendingString:@"_depth32"];
    } else if (!earlyReplay && depthOutput) {
        entry = [entry stringByAppendingString:@"_depth"];
    }
    if (!earlyReplay && samples > 1 && !ps->depthOutput &&
        (recipe->depth32 || depthOutput)) {
        entry = [entry stringByAppendingString:@"_ms"];
    }
    if (blendMode == 1) {
        entry = [entry stringByAppendingString:@"_blend"];
    }
    if (earlyReplay) {
        entry = samples > 1 ? @"thufur_ps_capture_early_ms"
                            : @"thufur_ps_capture_early";
    }
    /* Bit i is function constant i. */
    uint64_t constants = (uint64_t)recipe->statistics << THUFUR_COLOR_TARGETS |
                         (uint64_t)recipe->masked << 33;
    if (colorFormat != MTLPixelFormatInvalid && recipe->targets &&
        blendMode == 0 && ps->interface.major >= 4) {
        uint64_t typed = 0;
        for (unsigned i = 0; i < THUFUR_COLOR_TARGETS; i++) {
            uint32_t type = 0;
            for (uint32_t format = 1; format <= 150; format++) {
                if (thufur_render_unit(format) &&
                    native_color_format(format) == recipe->targetFormats[i]) {
                    type = thufur_texel_type(format);
                    break;
                }
            }
            if (recipe->targetFormats[i] != MTLPixelFormatInvalid) {
                typed |= 1ull << (9 + i * 3 + type);
            }
        }
        /* One float target at the first slot is what the plain entry point
         * writes, so a shader drawn with and without blending, and its
         * guessed prefetch, compile one library. */
        BOOL plain = typed == 1ull << 9 && ([entry isEqual:@"thufur_ps"] ||
                                            [entry isEqual:@"thufur_ps_depth"]);
        if (!plain) {
            constants |= typed;
            entry = depthOutput ? @"thufur_ps_typed_depth" : @"thufur_ps_typed";
        }
    } else if (colorFormat != MTLPixelFormatInvalid && recipe->targets &&
               blendMode < 2 && !componentType) {
        for (unsigned i = 0; i < THUFUR_COLOR_TARGETS; i++) {
            if (recipe->targetFormats[i] != MTLPixelFormatInvalid) {
                constants |= 1ull << i;
            }
        }
        entry = depthOutput ? @"thufur_ps_targets_depth" : @"thufur_ps_targets";
    }
    p.fragmentFunction = shader_function(r, ps, entry, variant, constants);
    if (!p.fragmentFunction) {
        return nil;
    }
    p.depthAttachmentPixelFormat = depthFormat;
    p.stencilAttachmentPixelFormat = stencilFormat;
    MTLRenderPipelineColorAttachmentDescriptor *a = p.colorAttachments[0];
    a.pixelFormat = colorFormat;
    unsigned mask = colorFormat != MTLPixelFormatInvalid && ps->colorOutput
                        ? blend[THUFUR_BLEND_WRITE_MASK]
                        : 0;
    a.writeMask = (mask & 1 ? MTLColorWriteMaskRed : 0) |
                  (mask & 2 ? MTLColorWriteMaskGreen : 0) |
                  (mask & 4 ? MTLColorWriteMaskBlue : 0) |
                  (alpha && (mask & 8) ? MTLColorWriteMaskAlpha : 0);
    if (blendMode >= 2) {
        /* Color payloads use a buffer; the sole attachment records coverage
         * after the real depth/stencil test. */
        a.pixelFormat = MTLPixelFormatR8Uint;
        a.writeMask = MTLColorWriteMaskRed;
    }
    if (blendMode >= 5) {
        /* Forced samples write coverage or the target from the shader, with
         * no attachment to set the raster count. */
        a.pixelFormat = MTLPixelFormatInvalid;
    }
    if (colorFormat != MTLPixelFormatInvalid && blend[THUFUR_BLEND_ENABLE] &&
        !blendMode) {
        static const MTLBlendFactor factors[] = {
            0,
            MTLBlendFactorZero,
            MTLBlendFactorOne,
            MTLBlendFactorSourceColor,
            MTLBlendFactorOneMinusSourceColor,
            MTLBlendFactorSourceAlpha,
            MTLBlendFactorOneMinusSourceAlpha,
            MTLBlendFactorDestinationAlpha,
            MTLBlendFactorOneMinusDestinationAlpha,
            MTLBlendFactorDestinationColor,
            MTLBlendFactorOneMinusDestinationColor,
            MTLBlendFactorSourceAlphaSaturated,
            MTLBlendFactorBlendColor,
            MTLBlendFactorOneMinusBlendColor,
            MTLBlendFactorSource1Color,
            MTLBlendFactorOneMinusSource1Color,
            MTLBlendFactorSource1Alpha,
            MTLBlendFactorOneMinusSource1Alpha,
            [18] = MTLBlendFactorBlendAlpha,
            [19] = MTLBlendFactorOneMinusBlendAlpha};
        static const MTLBlendOperation equations[] = {
            0,
            MTLBlendOperationAdd,
            MTLBlendOperationSubtract,
            MTLBlendOperationReverseSubtract,
            MTLBlendOperationMin,
            MTLBlendOperationMax};
        unsigned src = blend[THUFUR_BLEND_SRC], dst = blend[THUFUR_BLEND_DST],
                 eq = blend[THUFUR_BLEND_EQUATION];
        unsigned sa =
            blend[THUFUR_BLEND_SEPARATE] ? blend[THUFUR_BLEND_SRC_ALPHA] : src;
        unsigned da =
            blend[THUFUR_BLEND_SEPARATE] ? blend[THUFUR_BLEND_DST_ALPHA] : dst;
        unsigned ea = blend[THUFUR_BLEND_SEPARATE]
                          ? blend[THUFUR_BLEND_EQUATION_ALPHA]
                          : eq;
        a.blendingEnabled = YES;
        a.sourceRGBBlendFactor = factors[src];
        a.destinationRGBBlendFactor = factors[dst];
        a.rgbBlendOperation = equations[eq];
        a.sourceAlphaBlendFactor = sa == 11 ? MTLBlendFactorOne : factors[sa];
        a.destinationAlphaBlendFactor = factors[da];
        a.alphaBlendOperation = equations[ea];
    }
    for (unsigned i = 0;
         recipe->targets && blendMode != 2 && i < THUFUR_COLOR_TARGETS; i++) {
        MTLRenderPipelineColorAttachmentDescriptor *color =
            p.colorAttachments[i];
        color.pixelFormat = recipe->targetFormats[i];
        unsigned mask = ps->colorMask & (1u << i) ? recipe->targetMasks[i] : 0;
        color.writeMask = (mask & 1 ? MTLColorWriteMaskRed : 0) |
                          (mask & 2 ? MTLColorWriteMaskGreen : 0) |
                          (mask & 4 ? MTLColorWriteMaskBlue : 0) |
                          (mask & 8 ? MTLColorWriteMaskAlpha : 0);
        color.blendingEnabled = NO;
    }
    uint64_t described =
        r->profile ? clock_gettime_nsec_np(CLOCK_UPTIME_RAW) : 0;
    NSError *error = nil;
    id<MTLRenderPipelineState> result = render_pipeline(r, p, &error);
    /* Apple's backend compiler crashes on some fragment programs, and its
     * crash fails whatever else it was compiling: a failed state builds once
     * more, from a fragment library compiled for size with safe math. */
    if (!result && !(variant & MetalEntryPlain)) {
        metal_report(THUFUR_REPORT_WARNING, error.description.UTF8String,
                     "Building a render pipeline failed; it is built again "
                     "with safe math");
        p.fragmentFunction =
            shader_function(r, ps, entry, variant | MetalEntryPlain, constants);
        error = nil;
        result = p.fragmentFunction ? render_pipeline(r, p, &error) : nil;
    }
    if (r->profile) {
        fprintf(stderr,
                "thufur_metal pipeline_miss function_us=%llu state_us=%llu\n",
                (described - began) / 1000,
                (clock_gettime_nsec_np(CLOCK_UPTIME_RAW) - described) / 1000);
    }
    if (!result) {
        metal_report(THUFUR_REPORT_ERROR, error.description.UTF8String,
                     "Building a render pipeline failed");
    }
    return result;
}

id<MTLRenderPipelineState> pipeline_state(MetalPipeline *pipeline)
{
    if (!pipeline) {
        return nil;
    }
    dispatch_group_wait(pipeline->built, DISPATCH_TIME_FOREVER);
    return pipeline.state;
}

/* A preparation does not wait for its builds: the batch that needs them
 * starts once `built` says they are done, before any of it runs. */
static void preparation_add(MetalContext *r, NSData *key,
                            MetalPipeline *pipeline)
{
    r->preparing.pipelines[key] = pipeline;
    if (dispatch_group_wait(pipeline->built, DISPATCH_TIME_NOW)) {
        [r->building addObject:pipeline];
    }
}

MetalPipeline *pipeline_recipe(MetalContext *r, MetalShader *vs,
                               MetalShader *ps,
                               const MetalPipelineRecipe *recipe)
{
    const uint32_t *blend = recipe->blend;
    BOOL alpha = recipe->alpha;
    MTLPixelFormat colorFormat = recipe->colorFormat;
    uint32_t blendMode = recipe->blendMode;
    PipelineShape shape = pipeline_shape(vs, ps, recipe);
    /* Dynamic blend color and disabled factors do not describe a pipeline.
     * Normalize shared/separate alpha to the effective descriptor values. */
    uint32_t effective[THUFUR_BLEND_COUNT] = {0};
    effective[THUFUR_BLEND_WRITE_MASK] =
        colorFormat != MTLPixelFormatInvalid
            ? blend[THUFUR_BLEND_WRITE_MASK] & (alpha ? 15 : 7)
            : 0;
    if (colorFormat != MTLPixelFormatInvalid && blend[THUFUR_BLEND_ENABLE] &&
        !blendMode) {
        effective[THUFUR_BLEND_ENABLE] = effective[THUFUR_BLEND_SEPARATE] = 1;
        for (unsigned i = THUFUR_BLEND_SRC; i <= THUFUR_BLEND_EQUATION; i++) {
            effective[i] = blend[i];
        }
        effective[THUFUR_BLEND_SRC_ALPHA] =
            blend[blend[THUFUR_BLEND_SEPARATE] ? THUFUR_BLEND_SRC_ALPHA
                                               : THUFUR_BLEND_SRC];
        effective[THUFUR_BLEND_DST_ALPHA] =
            blend[blend[THUFUR_BLEND_SEPARATE] ? THUFUR_BLEND_DST_ALPHA
                                               : THUFUR_BLEND_DST];
        effective[THUFUR_BLEND_EQUATION_ALPHA] =
            blend[blend[THUFUR_BLEND_SEPARATE] ? THUFUR_BLEND_EQUATION_ALPHA
                                               : THUFUR_BLEND_EQUATION];
        if (effective[THUFUR_BLEND_SRC_ALPHA] == 11) {
            effective[THUFUR_BLEND_SRC_ALPHA] = 2;
        }
    }
    MetalPipelineKey value = {0};
    memcpy(value.blend, effective, sizeof(effective));
    uintptr_t identity[] = {
        0,
        0,
        colorFormat,
        recipe->depthFormat,
        recipe->stencilFormat,
        recipe->retained,
        blendMode,
        recipe->flat | (shape.depthOutput << 1) | (recipe->masked << 2) |
            (recipe->samples << 8) | (recipe->depth32 << 16) |
            (recipe->statistics << 17) | (recipe->primitiveWidth << 18) |
            (shape.variant << 24)};
    memcpy(value.identity, identity, sizeof(identity));
    for (unsigned i = 0; recipe->targets && i < THUFUR_COLOR_TARGETS; i++) {
        value.targetFormats[i] = recipe->targetFormats[i];
        value.targetMasks[i] = recipe->targetMasks[i];
    }
    if (r->selectedPreparation) {
        for (NSData *candidate in r->selectedPreparation.pipelines) {
            MetalPipeline *prepared =
                r->selectedPreparation.pipelines[candidate];
            MetalPipelineKey wanted =
                *(const MetalPipelineKey *)candidate.bytes;
            wanted.identity[0] = wanted.identity[1] = 0;
            const MetalPipelineRecipe *previous = prepared.recipe.bytes;
            if (previous->supersample == recipe->supersample &&
                !memcmp(&wanted, &value, sizeof(value)) &&
                [prepared.vertexShader.source isEqualToString:vs.source] &&
                [prepared.pixelShader.source isEqualToString:ps.source]) {
                r->pipelineHits++;
                return prepared;
            }
        }
        metal_report(THUFUR_REPORT_ERROR, NULL,
                     "Pipeline %u of context %u was not prepared",
                     r->selectedPreparation.lease.slot,
                     r->selectedPreparation.lease.context);
        return nil;
    }
    /* A source's entry points are told apart by the state above. */
    value.identity[0] = (uintptr_t)(__bridge void *)vs.entries;
    value.identity[1] = (uintptr_t)(__bridge void *)ps.entries;
    /* Consecutive draws mostly share a pipeline: comparing the key saves
     * boxing and hashing it for the table. */
    if (r->lastPipeline && !r->preparing &&
        !memcmp(&value, &r->lastPipelineKey, sizeof(value))) {
        r->lastPipeline.lastUse = ++r->pipelineClock;
        r->pipelineHits++;
        return r->lastPipeline;
    }
    NSData *key = [NSData dataWithBytes:&value length:sizeof(value)];
    MetalPipeline *cached = r->pipelines[key];
    if (cached) {
        cached.lastUse = ++r->pipelineClock;
        r->pipelineHits++;
        if (r->preparing) {
            preparation_add(r, key, cached);
        }
        r->lastPipelineKey = value;
        r->lastPipeline = cached;
        return cached;
    }
    if (!r->preparing && defer_draw(r)) {
        return nil;
    }
    r->pipelineMisses++;
    /* Keep a game's whole pipeline set; evicting one means specializing its
     * functions again on the next archive hit. */
    if (r->pipelines.count >= 4096) {
        NSData *oldest = nil;
        for (NSData *candidate in r->pipelines) {
            if (!oldest || r->pipelines[candidate].lastUse <
                               r->pipelines[oldest].lastUse) {
                oldest = candidate;
            }
        }
        [r->pipelines removeObjectForKey:oldest];
        r->pipelineEvictions++;
    }
    MetalPipeline *made = [MetalPipeline new];
    made->built = dispatch_group_create();
    /* A toolkit draws a cached texture once and never repairs it, so work off
     * the adapter's thread waits for a desktop's light shaders. A cold cache
     * takes up to most of a second over them, and Windows resets an engine
     * after two. A game's large ones are waited for only briefly, and longer
     * waits for its lighter ones while those build would slow its load. */
    BOOL loading = r->pipelineQueue.operationCount != 0;
    BOOL small =
        vs.source.length + ps.source.length < (loading ? 160000 : 200000);
    int64_t patience = !small ? 30 : loading ? 300 : 1000;
    made->patience = dispatch_time(DISPATCH_TIME_NOW, patience * NSEC_PER_MSEC);
    made.vertexShader = vs;
    made.pixelShader = ps;
    made.recipe = [NSData dataWithBytes:recipe length:sizeof(*recipe)];
    made.lastUse = ++r->pipelineClock;
    r->pipelines[key] = made;
    r->lastPipelineKey = value;
    r->lastPipeline = made;
    dispatch_group_enter(made->built);
    [small ? r->smallPipelineQueue : r->pipelineQueue addOperationWithBlock:^{
      @autoreleasepool {
          made.state = pipeline_build(r, vs, ps, made.recipe.bytes);
          dispatch_group_leave(made->built);
      }
    }];
    if (r->preparing) {
        preparation_add(r, key, made);
    }
    return made;
}

BOOL sampler_reduction(MetalContext *r)
{
    if (@available(macOS 26.0, *)) {
        return [r->device supportsFamily:MTLGPUFamilyApple10];
    }
    return NO;
}

id<MTLSamplerState> sampler_state(MetalContext *r, unsigned min, unsigned mag,
                                  unsigned u, unsigned v, unsigned w,
                                  unsigned mipFilter, unsigned anisotropy,
                                  unsigned base, float minLod, float maxLod,
                                  unsigned reduction, unsigned compare)
{
    /* D3D chooses MIN/MAG after sampler clamping; Metal chooses from the
     * footprint. A clamp crossing zero makes one filter apply everywhere. */
    maxLod = MAX(minLod, maxLod);
    if (minLod > 0) {
        mag = min;
    } else if (maxLod <= 0) {
        min = mag;
        anisotropy = 1;
    }
    minLod = MAX((float)base, minLod);
    maxLod = MAX(minLod, maxLod);
    uint64_t words[2] = {min | mag << 4 | u << 8 | v << 12 | mipFilter << 16 |
                             anisotropy << 20 | base << 25 | (uint64_t)w << 33 |
                             (uint64_t)reduction << 37 |
                             (uint64_t)compare << 40,
                         0};
    memcpy((uint8_t *)words + 8, &minLod, 4);
    memcpy((uint8_t *)words + 12, &maxLod, 4);
    NSData *key = [NSData dataWithBytes:words length:sizeof(words)];
    id<MTLSamplerState> sampler = r->samplers[key];
    if (!sampler) {
        if (reduction && !sampler_reduction(r)) {
            return nil;
        }
        MTLSamplerDescriptor *sd = [MTLSamplerDescriptor new];
        sd.supportArgumentBuffers = YES;
        sd.minFilter = min >= 2 ? MTLSamplerMinMagFilterLinear
                                : MTLSamplerMinMagFilterNearest;
        sd.magFilter = mag >= 2 ? MTLSamplerMinMagFilterLinear
                                : MTLSamplerMinMagFilterNearest;
        sd.sAddressMode = u == 1   ? MTLSamplerAddressModeRepeat
                          : u == 2 ? MTLSamplerAddressModeMirrorRepeat
                          : u == 4 ? MTLSamplerAddressModeClampToBorderColor
                                   : MTLSamplerAddressModeClampToEdge;
        sd.tAddressMode = v == 1   ? MTLSamplerAddressModeRepeat
                          : v == 2 ? MTLSamplerAddressModeMirrorRepeat
                          : v == 4 ? MTLSamplerAddressModeClampToBorderColor
                                   : MTLSamplerAddressModeClampToEdge;
        sd.rAddressMode = w == 1   ? MTLSamplerAddressModeRepeat
                          : w == 2 ? MTLSamplerAddressModeMirrorRepeat
                          : w == 4 ? MTLSamplerAddressModeClampToBorderColor
                                   : MTLSamplerAddressModeClampToEdge;
        sd.mipFilter = mipFilter == 2   ? MTLSamplerMipFilterLinear
                       : mipFilter == 1 ? MTLSamplerMipFilterNearest
                                        : MTLSamplerMipFilterNotMipmapped;
        sd.maxAnisotropy = anisotropy;
        sd.borderColor = MTLSamplerBorderColorTransparentBlack;
        sd.lodMinClamp = minLod;
        sd.lodMaxClamp = maxLod;
        if (reduction) {
            if (@available(macOS 26.0, *)) {
                sd.reductionMode = reduction == 1
                                       ? MTLSamplerReductionModeMinimum
                                       : MTLSamplerReductionModeMaximum;
            }
        }
        if (compare & 15) {
            /* D3D comparisons count from NEVER at one; bit 4 asks for a
             * border of one. */
            sd.compareFunction = (MTLCompareFunction)((compare & 15) - 1);
            if (compare & 16) {
                sd.borderColor = MTLSamplerBorderColorOpaqueWhite;
            }
        }
        /* No mip filtering still needs the derived LOD to
         * select minification rather than magnification. */
        sampler = [r->device newSamplerStateWithDescriptor:sd];
        if (!sampler) {
            return nil;
        }
        r->samplers[key] = sampler;
    }
    return sampler;
}
