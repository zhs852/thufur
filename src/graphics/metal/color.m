#include "internal.h"
#include "thufur/pixels.h"
#include "blend-source.h"
#include "color-source.h"

/* What a logic operation's result stays within, per channel. */
static const uint32_t *thufur_channel_bits(id<MTLTexture> texture)
{
    static const uint32_t bits[4][4] = {
        {8, 8, 8, 8}, {16, 16, 16, 16}, {32, 32, 32, 32}, {10, 10, 10, 2}};
    switch (texture.pixelFormat) {
    case MTLPixelFormatR8Uint:
    case MTLPixelFormatR8Sint:
    case MTLPixelFormatRG8Uint:
    case MTLPixelFormatRG8Sint:
    case MTLPixelFormatRGBA8Uint:
    case MTLPixelFormatRGBA8Sint:
        return bits[0];
    case MTLPixelFormatR16Uint:
    case MTLPixelFormatR16Sint:
    case MTLPixelFormatRG16Uint:
    case MTLPixelFormatRG16Sint:
    case MTLPixelFormatRGBA16Uint:
    case MTLPixelFormatRGBA16Sint:
        return bits[1];
    case MTLPixelFormatRGB10A2Uint:
        return bits[3];
    default:
        return bits[2];
    }
}

static id<MTLRenderPipelineState>
color_pipeline(MetalContext *r, MTLPixelFormat format, uint32_t mask,
               uint32_t samples, uint32_t type)
{
    NSUInteger key = (format << 4) | mask | ((NSUInteger)samples << 32) |
                     ((NSUInteger)type << 40);
    if (!r->colorPipelines[@(key)]) {
        NSError *error = nil;
        if (!r->colorLibrary) {
            NSString *source = [NSString
                stringWithFormat:
                    @"#include <metal_stdlib>\nusing namespace metal;\n%s\n%s",
                    blend_source, color_source];
            r->colorLibrary = builtin_library(r->device, source, "color");
        }
        MTLRenderPipelineDescriptor *p = [MTLRenderPipelineDescriptor new];
        p.inputPrimitiveTopology = MTLPrimitiveTopologyClassTriangle;
        p.rasterSampleCount = samples;
        p.vertexFunction =
            [r->colorLibrary newFunctionWithName:@"color_vertex"];
        NSString *entry = type == 1   ? (samples > 1 ? @"color_fragment_uint_ms"
                                                     : @"color_fragment_uint")
                          : type == 2 ? (samples > 1 ? @"color_fragment_int_ms"
                                                     : @"color_fragment_int")
                          : samples > 1 ? @"color_fragment_ms"
                                        : @"color_fragment";
        p.fragmentFunction = [r->colorLibrary newFunctionWithName:entry];
        p.colorAttachments[0].pixelFormat = format;
        p.colorAttachments[0].writeMask =
            (mask & 1 ? MTLColorWriteMaskRed : 0) |
            (mask & 2 ? MTLColorWriteMaskGreen : 0) |
            (mask & 4 ? MTLColorWriteMaskBlue : 0) |
            (mask & 8 ? MTLColorWriteMaskAlpha : 0);
        if (r->colorLibrary) {
            r->colorPipelines[@(key)] = render_pipeline(r, p, &error);
        }
        if (!r->colorPipelines[@(key)]) {
            metal_report(
                THUFUR_REPORT_ERROR,
                error.description.UTF8String ?: "allocation failed",
                "Building the built-in color conversion pipeline failed");
            return nil;
        }
    }
    return r->colorPipelines[@(key)];
}

/* One slot of coverage per pixel for each primitive of a group, sized so
 * groups stay large without much memory, and a copy of the target that the
 * operation changes atomically. */
static int color_logic_capture(MetalContext *r, MetalSurface *target,
                               uint32_t mask, MetalColorCapture *capture)
{
    id<MTLTexture> texture = target.texture;
    switch (texture.pixelFormat) {
    case MTLPixelFormatR8Uint:
        capture->format[0] = 1, capture->format[1] = 1;
        break;
    case MTLPixelFormatR16Uint:
        capture->format[0] = 1, capture->format[1] = 2;
        break;
    case MTLPixelFormatR32Uint:
        capture->format[0] = 1, capture->format[1] = 4;
        break;
    case MTLPixelFormatRGBA8Uint:
        capture->format[0] = 4, capture->format[1] = 1;
        break;
    case MTLPixelFormatRGBA16Uint:
        capture->format[0] = 4, capture->format[1] = 2;
        break;
    default:
        capture->format[0] = 4, capture->format[1] = 4;
        break;
    }
    uint64_t pixels = (uint64_t)target.width * target.height;
    uint32_t slots = 64;
    while (slots > 1 && pixels * slots * 4 > 32u << 20) {
        slots /= 2;
    }
    capture->rowBytes =
        (target.width * capture->format[0] * capture->format[1] + 3) & ~3u;
    uint64_t bytes = pixels * slots * 4;
    uint64_t copy = (uint64_t)capture->rowBytes * target.height;
    if (bytes > r->device.maxBufferLength) {
        return -2;
    }
    int status = reserve_transient(r, bytes + copy);
    if (status) {
        return status;
    }
    capture->split =
        [r->device newBufferWithLength:bytes
                               options:MTLResourceStorageModePrivate];
    capture->mirror =
        [r->device newBufferWithLength:copy
                               options:MTLResourceStorageModePrivate];
    if (!capture->split || !capture->mirror) {
        return -3;
    }
    for (id<MTLBuffer> buffer in @[ capture->split, capture->mirror ]) {
        status = track_working(r, buffer, buffer.allocatedSize);
        if (status) {
            return status;
        }
        capture->bytes += buffer.allocatedSize;
    }
    capture->slots = slots;
    capture->generation = 0;
    capture->writeMask = mask;
    capture->logicTarget = texture;
    capture->layout[0] = target.width;
    capture->layout[1] = target.height;
    const uint32_t *bits = thufur_channel_bits(texture);
    for (unsigned i = 0; i < 4; i++) {
        capture->channels[i] = bits[i] < 32 ? (1u << bits[i]) - 1 : ~0u;
    }
    return 0;
}

static MTLTextureDescriptor *capture_texture(MetalSurface *target,
                                             MTLPixelFormat format)
{
    MTLTextureDescriptor *d =
        [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:format
                                                           width:target.width
                                                          height:target.height
                                                       mipmapped:NO];
    if (target.samples > 1) {
        d.textureType = MTLTextureType2DMultisampleArray;
        d.sampleCount = target.samples;
    } else {
        d.textureType = MTLTextureType2DArray;
    }
    d.arrayLength = MAX(1u, target.volume);
    d.storageMode = MTLStorageModePrivate;
    return d;
}

int color_capture(MetalContext *r, MetalSurface *target, uint32_t mask,
                  const MetalTargets *targets, BOOL dual, BOOL early,
                  uint32_t forced, uint64_t staging, MetalColorCapture *capture)
{
    if (capture->logic) {
        return color_logic_capture(r, target, mask, capture);
    }
    uint64_t pixels = (uint64_t)target.width * target.height *
                      MAX(1u, target.samples) * MAX(1u, target.volume);
    uint64_t bytes = pixels * (early ? 2 : 1) + staging;
    uint64_t sourceBytes = 0;
    capture->layout[0] = target.width;
    capture->layout[1] = target.height;
    capture->layout[2] = MAX(1u, target.samples);
    capture->layout[3] = MAX(1u, target.volume);
    capture->mrt = targets != NULL;
    capture->dual = dual;
    for (unsigned i = 0; i < THUFUR_COLOR_TARGETS; i++) {
        MetalSurface *view = targets  ? targets->views[i]
                             : i == 0 ? target
                                      : nil;
        capture->views[i] = view;
        if (view || (dual && i == 1)) {
            capture->offsets[i] = sourceBytes;
            capture->layout[4] |= 1u << i;
            sourceBytes += pixels * 16;
        }
        if (view) {
            bytes += pixels * thufur_render_unit(view.format);
        }
    }
    sourceBytes = MAX(16u, sourceBytes);
    if (sourceBytes > r->device.maxBufferLength) {
        return -2;
    }
    int status = reserve_transient(r, bytes + sourceBytes);
    if (status) {
        return status;
    }
    capture->source =
        [r->device newBufferWithLength:sourceBytes
                               options:MTLResourceStorageModePrivate];
    if (!capture->source) {
        return -3;
    }
    status = track_working(r, capture->source, capture->source.allocatedSize);
    if (status) {
        return status;
    }
    capture->bytes += capture->source.allocatedSize;
    for (unsigned i = 0; i < THUFUR_COLOR_TARGETS; i++) {
        MetalSurface *view = capture->views[i];
        if (!view) {
            continue;
        }
        capture->program[i] = color_pipeline(
            r, view.texture.pixelFormat, targets ? targets->masks[i] : mask,
            MAX(1u, view.samples), thufur_texel_type(view.format));
        if (!capture->program[i]) {
            return -4;
        }
        MTLTextureDescriptor *d =
            capture_texture(target, view.texture.pixelFormat);
        d.usage = MTLTextureUsageShaderRead |
                  (view.samples > 1 ? MTLTextureUsageRenderTarget : 0);
        id<MTLTexture> texture = [r->device newTextureWithDescriptor:d];
        if (!texture) {
            return -3;
        }
        status = track_working(r, texture, texture.allocatedSize);
        if (status) {
            return status;
        }
        capture->bytes += texture.allocatedSize;
        capture->destination[i] = texture;
    }
    {
        MTLTextureDescriptor *d = capture_texture(target, MTLPixelFormatR8Uint);
        d.usage = MTLTextureUsageShaderRead | MTLTextureUsageRenderTarget |
                  (forced ? MTLTextureUsageShaderWrite : 0);
        capture->coverage = [r->device newTextureWithDescriptor:d];
        if (!capture->coverage) {
            return -3;
        }
        status = track_working(r, capture->coverage,
                               capture->coverage.allocatedSize);
        if (status) {
            return status;
        }
        capture->bytes += capture->coverage.allocatedSize;
        if (early) {
            capture->earlyCoverage = [r->device newTextureWithDescriptor:d];
            if (!capture->earlyCoverage) {
                return -3;
            }
            status = track_working(r, capture->earlyCoverage,
                                   capture->earlyCoverage.allocatedSize);
            if (status) {
                return status;
            }
            capture->bytes += capture->earlyCoverage.allocatedSize;
        }
    }
    capture->forced = forced;
    if (forced) {
        uint64_t length = (uint64_t)target.width * target.height *
                          capture->layout[3] * sizeof(uint32_t);
        capture->split =
            length <= r->device.maxBufferLength
                ? [r->device newBufferWithLength:length
                                         options:MTLResourceStorageModePrivate]
                : nil;
        if (!capture->split) {
            return -3;
        }
        int result =
            track_working(r, capture->split, capture->split.allocatedSize);
        if (result) {
            return result;
        }
        capture->bytes += capture->split.allocatedSize;
    }
    return 0;
}

/* A primitive under forced samples: passes record each set's coverage per
 * pixel, then shade each pixel once with all of it, recording its capture and
 * coverage for the resolve. */
static int color_forced(MetalContext *r, MetalColorCapture *capture,
                        id<MTLCommandBuffer> command,
                        const MetalPrimitive *value,
                        const ThufurFragmentParams *params,
                        id<MTLBuffer> visibility, MetalPrimitiveEncode encode)
{
    MTLRenderPassDescriptor *clear =
        [MTLRenderPassDescriptor renderPassDescriptor];
    clear.renderTargetArrayLength = capture->layout[3];
    clear.colorAttachments[0].texture = capture->coverage;
    clear.colorAttachments[0].loadAction = MTLLoadActionClear;
    clear.colorAttachments[0].storeAction = MTLStoreActionStore;
    clear.colorAttachments[0].clearColor = MTLClearColorMake(0, 0, 0, 0);
    id<MTLRenderCommandEncoder> render =
        [command renderCommandEncoderWithDescriptor:clear];
    if (!render) {
        return -4;
    }
    r->renderPasses++;
    [render endEncoding];
    uint32_t samples = forced_samples(r, capture->forced);
    uint32_t sets = capture->forced / samples;
    for (uint32_t shade = 0; shade < 2; shade++) {
        for (uint32_t set = 0; set < sets; set++) {
            MTLRenderPassDescriptor *pass =
                [MTLRenderPassDescriptor renderPassDescriptor];
            pass.renderTargetArrayLength = capture->layout[3];
            pass.renderTargetWidth = capture->layout[0];
            pass.renderTargetHeight = capture->layout[1];
            pass.defaultRasterSampleCount = samples;
            if (sets > 1) {
                forced_positions(pass, capture->forced, samples, set);
            } else {
                multisample_positions(r, pass, samples, YES);
            }
            /* Occlusion counts the samples the recording passes cover. */
            if (!shade) {
                pass.visibilityResultBuffer = visibility;
            }
            render = [command renderCommandEncoderWithDescriptor:pass];
            if (!render) {
                return -4;
            }
            r->renderPasses++;
            if (visibility && !shade) {
                [render setVisibilityResultMode:MTLVisibilityResultModeCounting
                                         offset:query_offset(r)];
            }
            encode(render, value, params);
            const uint32_t state[4] = {capture->layout[0], set * samples, shade,
                                       capture->layout[1]};
            [render setFragmentBuffer:capture->source offset:0 atIndex:8];
            [render setFragmentBytes:capture->layout
                              length:sizeof(capture->layout)
                             atIndex:3];
            [render setFragmentBuffer:capture->split offset:0 atIndex:28];
            [render setFragmentBytes:state length:sizeof(state) atIndex:29];
            [render setFragmentTexture:capture->coverage atIndex:34];
            [render drawPrimitives:value->type
                       vertexStart:value->first
                       vertexCount:value->count];
            [render endEncoding];
        }
    }
    return 0;
}

/* Groups of primitives under sixteen forced samples and an unordered logic
 * operation: passes record each set in each primitive's slot, then as many
 * shade each primitive once per pixel, from whichever set reaches it first. */
static int color_logic_primitive(MetalContext *r, MetalColorCapture *capture,
                                 const MetalPrimitive *primitive,
                                 const ThufurFragmentParams *params,
                                 MetalPrimitiveEncode encode)
{
    uint32_t size = primitive->type == MTLPrimitiveTypeTriangle ? 3
                    : primitive->type == MTLPrimitiveTypeLine   ? 2
                                                                : 1;
    uint32_t group = capture->slots * size;
    uint32_t samples = forced_samples(r, 16), sets = 16 / samples;
    if (!primitive->count) {
        return 0;
    }
    id<MTLCommandBuffer> command = capture->command ?: ordered_command(r);
    capture->command = nil;
    MTLSize extent = MTLSizeMake(capture->layout[0], capture->layout[1], 1);
    id<MTLBlitCommandEncoder> copy = [command blitCommandEncoder];
    if (!copy) {
        return -4;
    }
    [copy copyFromTexture:capture->logicTarget
                     sourceSlice:0
                     sourceLevel:0
                    sourceOrigin:MTLOriginMake(0, 0, 0)
                      sourceSize:extent
                        toBuffer:capture->mirror
               destinationOffset:0
          destinationBytesPerRow:capture->rowBytes
        destinationBytesPerImage:capture->mirror.length];
    [copy endEncoding];
    for (uint32_t first = 0; first < primitive->count; first += group) {
        if (!capture->generation || capture->generation == 0x7fff) {
            id<MTLBlitCommandEncoder> blit = [command blitCommandEncoder];
            if (!blit) {
                return -4;
            }
            [blit fillBuffer:capture->split
                       range:NSMakeRange(0, capture->split.length)
                       value:0];
            [blit endEncoding];
            capture->generation = 0;
        }
        capture->generation++;
        id<MTLBuffer> visibility = nil;
        if (r->querySelected) {
            int result = query_prepare(r, sets, &visibility);
            if (result) {
                return result;
            }
        }
        MetalPrimitive value = *primitive;
        value.first += first;
        value.count = MIN(group, primitive->count - first);
        uint32_t state[12] = {capture->layout[0],
                              capture->slots,
                              0,
                              capture->generation,
                              capture->logic,
                              capture->writeMask,
                              capture->rowBytes,
                              capture->format[0] | capture->format[1] << 8,
                              capture->channels[0],
                              capture->channels[1],
                              capture->channels[2],
                              capture->channels[3]};
        for (uint32_t pass = 0; pass < 2 * sets; pass++) {
            MTLRenderPassDescriptor *descriptor =
                [MTLRenderPassDescriptor renderPassDescriptor];
            descriptor.renderTargetWidth = capture->layout[0];
            descriptor.renderTargetHeight = capture->layout[1];
            descriptor.defaultRasterSampleCount = samples;
            forced_positions(descriptor, 16, samples, pass % sets);
            /* Occlusion counts the samples the recording passes cover. */
            if (pass < sets) {
                descriptor.visibilityResultBuffer = visibility;
            }
            id<MTLRenderCommandEncoder> render =
                [command renderCommandEncoderWithDescriptor:descriptor];
            if (!render) {
                return -4;
            }
            r->renderPasses++;
            if (visibility && pass < sets) {
                [render setVisibilityResultMode:MTLVisibilityResultModeCounting
                                         offset:query_offset(r)];
            }
            encode(render, &value, params);
            /* A set's first bit, or sixteen to shade. */
            state[2] = MIN(pass * samples, 16u);
            [render setFragmentBuffer:capture->split offset:0 atIndex:28];
            [render setFragmentBytes:state length:sizeof(state) atIndex:29];
            [render setFragmentBuffer:capture->mirror offset:0 atIndex:30];
            [render drawPrimitives:value.type
                       vertexStart:value.first
                       vertexCount:value.count];
            [render endEncoding];
        }
    }
    copy = [command blitCommandEncoder];
    if (!copy) {
        return -4;
    }
    [copy copyFromBuffer:capture->mirror
               sourceOffset:0
          sourceBytesPerRow:capture->rowBytes
        sourceBytesPerImage:capture->mirror.length
                 sourceSize:extent
                  toTexture:capture->logicTarget
           destinationSlice:0
           destinationLevel:0
          destinationOrigin:MTLOriginMake(0, 0, 0)];
    [copy endEncoding];
    if (enqueue(r, command)) {
        return -4;
    }
    capture->submitted = YES;
    return 0;
}

int color_primitive(MetalContext *r, MetalColorCapture *capture,
                    MetalSurface *target, MetalSurface *depth,
                    const MetalPrimitive *primitive,
                    const ThufurFragmentParams *params,
                    const float (*positions)[4], MetalPrimitiveEncode encode)
{
    if (capture->logic) {
        return color_logic_primitive(r, capture, primitive, params, encode);
    }
    uint32_t size = primitive->type == MTLPrimitiveTypeTriangle ? 3
                    : primitive->type == MTLPrimitiveTypeLine   ? 2
                                                                : 1;
    uint32_t sets = capture->forced
                        ? capture->forced / forced_samples(r, capture->forced)
                        : 1;
    for (uint32_t first = 0; first < primitive->count; first += size) {
        /* Geometry has already run; identical vertices cover no samples. */
        if (positions && size == 3 &&
            primitive->fill == MTLTriangleFillModeFill) {
            const float (*p)[4] = positions + primitive->first + first;
            if (!memcmp(p, p + 1, sizeof(*p)) ||
                !memcmp(p + 1, p + 2, sizeof(*p)) ||
                !memcmp(p, p + 2, sizeof(*p))) {
                continue;
            }
        }
        id<MTLBuffer> visibility = nil;
        if (r->querySelected) {
            int result = query_prepare(r, sets, &visibility);
            if (result) {
                return result;
            }
        }
        id<MTLCommandBuffer> command = capture->command ?: ordered_command(r);
        capture->command = nil;
        id<MTLBlitCommandEncoder> blit = [command blitCommandEncoder];
        if (!blit) {
            return -4;
        }
        for (unsigned i = 0; i < THUFUR_COLOR_TARGETS; i++) {
            if (!capture->views[i]) {
                continue;
            }
            for (unsigned layer = 0; layer < capture->layout[3]; layer++) {
                MetalSurface *view = capture->views[i];
                [blit copyFromTexture:view.texture
                          sourceSlice:view.kind == THUFUR_TEXTURE_2D_ARRAY
                                          ? layer
                                          : 0
                          sourceLevel:0
                         sourceOrigin:MTLOriginMake(
                                          0, 0,
                                          view.depthPlane +
                                              (view.kind == THUFUR_TEXTURE_3D
                                                   ? layer
                                                   : 0))
                           sourceSize:MTLSizeMake(target.width, target.height,
                                                  1)
                            toTexture:capture->destination[i]
                     destinationSlice:layer
                     destinationLevel:0
                    destinationOrigin:MTLOriginMake(0, 0, 0)];
            }
        }
        if (capture->split) {
            [blit fillBuffer:capture->split
                       range:NSMakeRange(0, capture->split.length)
                       value:0];
        }
        [blit endEncoding];
        MetalPrimitive value = *primitive;
        value.first += first;
        value.count = size;
        MTLRenderPassDescriptor *pass = nil;
        id<MTLRenderCommandEncoder> render = nil;
        if (capture->forced) {
            int result = color_forced(r, capture, command, &value, params,
                                      visibility, encode);
            if (result) {
                return result;
            }
        } else {
            pass = [MTLRenderPassDescriptor renderPassDescriptor];
            pass.renderTargetArrayLength = capture->layout[3];
            multisample_positions(r, pass, MAX(1u, target.samples),
                                  params->multisample[1] &&
                                      primitive->type != MTLPrimitiveTypeLine &&
                                      primitive->fill !=
                                          MTLTriangleFillModeLines &&
                                      !primitive->endpoint);
            pass.visibilityResultBuffer = visibility;
            pass.colorAttachments[0].texture = capture->coverage;
            pass.colorAttachments[0].loadAction = MTLLoadActionClear;
            pass.colorAttachments[0].storeAction = MTLStoreActionStore;
            pass.colorAttachments[0].clearColor = MTLClearColorMake(0, 0, 0, 0);
            if (depth.depthTexture) {
                pass.depthAttachment.texture = depth.depthTexture;
                pass.depthAttachment.loadAction = MTLLoadActionLoad;
                pass.depthAttachment.storeAction = MTLStoreActionStore;
            }
            if (depth.stencilTexture) {
                pass.stencilAttachment.texture = depth.stencilTexture;
                pass.stencilAttachment.loadAction = MTLLoadActionLoad;
                pass.stencilAttachment.storeAction = MTLStoreActionStore;
            }
            if (capture->earlyCoverage) {
                pass.colorAttachments[0].texture = capture->earlyCoverage;
                id<MTLRenderCommandEncoder> prepass =
                    [command renderCommandEncoderWithDescriptor:pass];
                if (!prepass) {
                    return -4;
                }
                r->renderPasses++;
                if (visibility) {
                    [prepass
                        setVisibilityResultMode:MTLVisibilityResultModeCounting
                                         offset:query_offset(r)];
                }
                MetalPrimitive test = value;
                test.program = capture->earlyProgram;
                encode(prepass, &test, params);
                [prepass drawPrimitives:test.type
                            vertexStart:test.first
                            vertexCount:test.count];
                [prepass endEncoding];
                pass.colorAttachments[0].texture = capture->coverage;
                value.depth = capture->earlyDisabledDepth;
            }
            render = [command renderCommandEncoderWithDescriptor:pass];
            if (!render) {
                return -4;
            }
            r->renderPasses++;
            if (visibility && !capture->earlyCoverage) {
                [render setVisibilityResultMode:MTLVisibilityResultModeCounting
                                         offset:query_offset(r)];
            }
            encode(render, &value, params);
            if (capture->earlyCoverage) {
                /* Legacy samplers and coverage textures occupy slots 0..31. */
                [render setFragmentTexture:capture->earlyCoverage atIndex:32];
            }
            [render setFragmentBuffer:capture->source offset:0 atIndex:8];
            [render setFragmentBytes:capture->layout
                              length:sizeof(capture->layout)
                             atIndex:3];
            [render drawPrimitives:value.type
                       vertexStart:value.first
                       vertexCount:value.count];
            [render endEncoding];
        }
        for (unsigned i = 0; i < THUFUR_COLOR_TARGETS; i++) {
            if (!capture->views[i]) {
                continue;
            }
            pass = [MTLRenderPassDescriptor renderPassDescriptor];
            pass.renderTargetArrayLength = capture->layout[3];
            pass.colorAttachments[0].texture = capture->views[i].texture;
            pass.colorAttachments[0].depthPlane = capture->views[i].depthPlane;
            pass.colorAttachments[0].loadAction = MTLLoadActionLoad;
            pass.colorAttachments[0].storeAction = MTLStoreActionStore;
            render = [command renderCommandEncoderWithDescriptor:pass];
            if (!render) {
                return -4;
            }
            r->renderPasses++;
            [render setRenderPipelineState:capture->program[i]];
            [render setFragmentBuffer:capture->source
                               offset:capture->offsets[i]
                              atIndex:1];
            [render setFragmentTexture:capture->coverage atIndex:1];
            [render setFragmentTexture:capture->destination[i] atIndex:2];
            [render setFragmentBuffer:capture->source
                               offset:capture->offsets[capture->dual ? 1 : i]
                              atIndex:2];
            struct {
                uint32_t blend[4], alpha[4];
                float color[4], quantization[4];
                uint32_t target[4];
                uint32_t logic[4], channels[4];
            } resolve = {0};
            memcpy(resolve.blend, params->blend, sizeof(resolve.blend));
            memcpy(resolve.alpha, params->blend + 4, sizeof(resolve.alpha));
            memcpy(resolve.color, params->color, sizeof(resolve.color));
            memcpy(resolve.quantization, params->values + 9, 2 * sizeof(float));
            resolve.target[0] = 1u << i;
            resolve.target[1] =
                thufur_render_scale(capture->views[i].format) != 0;
            resolve.target[2] = params->targets[i][3] != 0;
            resolve.target[3] = capture->dual;
            resolve.logic[0] = params->logic[i];
            memcpy(resolve.channels,
                   thufur_channel_bits(capture->views[i].texture),
                   sizeof(resolve.channels));
            if (capture->mrt) {
                memcpy(resolve.blend, params->targetBlend[i],
                       3 * sizeof(uint32_t));
                memcpy(resolve.alpha, params->targetAlphaBlend[i],
                       3 * sizeof(uint32_t));
                resolve.blend[3] = params->targets[i][0] != 0;
                resolve.quantization[0] = MAX(0, params->targets[i][1]);
                resolve.quantization[1] = params->targets[i][2];
            }
            [render setFragmentBytes:&resolve length:sizeof(resolve) atIndex:0];
            [render drawPrimitives:MTLPrimitiveTypeTriangle
                       vertexStart:0
                       vertexCount:3
                     instanceCount:capture->layout[3]];
            [render endEncoding];
        }
        if (enqueue(r, command)) {
            return -4;
        }
        capture->submitted = YES;
    }
    return 0;
}

int color_finish(MetalContext *r, MetalColorCapture *capture, uint64_t staging)
{
    if (capture->submitted && r->pending.count) {
        // All packets reuse these resources in queue order. The final command
        // retains their charge, including across query-buffer retirement.
        uint64_t bytes = capture->bytes + staging;
        r->pending.lastObject.stagingBytes += bytes;
        r->stagingBytes += bytes;
    }
    return r->batch ? 0 : drain(r);
}
