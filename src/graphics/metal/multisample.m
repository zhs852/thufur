#include "internal.h"
#include "thufur/pixels.h"
#include "thufur/svga3d/multisample.h"
#include "multisample-source.h"

static int read_programs(MetalContext *);

id<MTLTexture> multisample_color(MetalSurface *s)
{
    uint32_t unit = thufur_render_unit(s.format);
    MTLPixelFormat format = unit == 1   ? MTLPixelFormatR8Uint
                            : unit == 2 ? MTLPixelFormatR16Uint
                            : unit == 4 ? MTLPixelFormatR32Uint
                            : unit == 8 ? MTLPixelFormatRG32Uint
                                        : MTLPixelFormatRGBA32Uint;
    return [s.texture newTextureViewWithPixelFormat:format];
}

void multisample_positions(MetalContext *r, MTLRenderPassDescriptor *pass,
                           unsigned samples, BOOL antialias)
{
    if (samples <= 1) {
        return;
    }
    pass.depthAttachment.storeActionOptions =
        MTLStoreActionOptionCustomSamplePositions;
    MTLSamplePosition positions[8];
    if (antialias) {
        [r->device getDefaultSamplePositions:positions count:samples];
    } else {
        for (unsigned i = 0; i < samples; i++) {
            positions[i] = (MTLSamplePosition){.5f, .5f};
        }
    }
    [pass setSamplePositions:positions count:samples];
}

uint32_t forced_samples(MetalContext *r, uint32_t forced)
{
    if (forced <= 4) {
        return forced;
    }
    return [r->device supportsTextureSampleCount:8] ? 8 : 4;
}

void forced_positions(MTLRenderPassDescriptor *pass, unsigned forced,
                      unsigned samples, unsigned set)
{
    static const int8_t eight[][2] = {{1, -3}, {-1, 3},  {5, 1}, {-3, -5},
                                      {-5, 5}, {-7, -1}, {3, 7}, {7, -7}};
    static const int8_t sixteen[][2] = {{1, 1},   {-1, -3}, {-3, 2},  {4, -1},
                                        {-5, -2}, {2, 5},   {5, 3},   {3, -5},
                                        {-2, 6},  {0, -7},  {-4, -6}, {-6, 4},
                                        {-8, 0},  {7, -4},  {6, 7},   {-7, -8}};
    const int8_t (*standard)[2] = forced == 16 ? sixteen : eight;
    MTLSamplePosition positions[8];
    for (unsigned i = 0; i < samples; i++) {
        const int8_t *at = standard[set * samples + i];
        positions[i] =
            MTLSamplePositionMake((8 + at[0]) / 16.f, (8 + at[1]) / 16.f);
    }
    [pass setSamplePositions:positions count:samples];
}

static uint32_t counts(void *opaque, uint32_t format)
{
    MetalContext *r = (__bridge MetalContext *)opaque;
    if (!r || !r->device.areProgrammableSamplePositionsSupported ||
        /* Capture blending and exact state need wide MSAA color formats. */
        (![r->device supportsFamily:MTLGPUFamilyApple7] &&
         ![r->device supportsFamily:MTLGPUFamilyMac2]) ||
        (format >= 3 && format <= 6 &&
         ![r->device supportsFamily:MTLGPUFamilyApple1]) ||
        (!thufur_render_unit(format) && !(format >= 7 && format <= 10) &&
         format != 38 && format != 61 && format != 76 && format != 80)) {
        return 0;
    }
    uint32_t mask = 0;
    for (unsigned n = 2; n <= 8; n *= 2) {
        if ([r->device supportsTextureSampleCount:n]) {
            mask |= 1u << n;
        }
    }
    return mask;
}

static int multisample_define(void *opaque, uint32_t sid, uint32_t width,
                              uint32_t height, uint32_t format,
                              uint32_t samples, uint32_t layers)
{
    MetalContext *r = (__bridge MetalContext *)opaque;
    if (!r || sid >= IMAGE_IDS || !width || !height ||
        width > THUFUR_TEXTURE_DIMENSION || height > THUFUR_TEXTURE_DIMENSION ||
        samples > 8 || !layers || layers > 2048 ||
        !(counts(opaque, format) & (1u << samples))) {
        return -1;
    }
    @autoreleasepool {
        @synchronized(context_lock(r)) {
            // State-transfer scratch belongs to the working set, not the image.
            uint32_t unit = thufur_render_unit(format);
            BOOL stencil =
                format == 9 || format == 10 || format == 61 || format == 80;
            uint64_t bytes = (uint64_t)width * height * samples * layers *
                             (unit ? unit
                                   : (format == 8 ? 2 : 4) + stencil +
                                         (format == 7 ? 4 : 0));
            MetalSurface *old = surface_at(r, sid);
            if ((uint64_t)width * height * samples *
                    (unit           ? unit
                     : format == 61 ? 8
                                    : 4) >
                r->device.maxBufferLength) {
                return -2;
            }
            int reserved = reserve_image(r, sid, old.bytes, bytes);
            if (reserved) {
                return reserved;
            }
            if (read_programs(r)) {
                return -4;
            }
            MetalPending *last = r->pending.lastObject;
            MetalSurface *s = [MetalSurface new];
            s.width = width;
            s.height = height;
            s.volume = layers;
            s.kind = layers > 1 ? THUFUR_TEXTURE_2D_ARRAY : THUFUR_TEXTURE_2D;
            s.format = format;
            s.samples = samples;
            s.bytes = bytes;
            if (format == 7) {
                s.depth = [NSMutableData dataWithLength:(size_t)width * height *
                                                        samples * layers * 4];
                if (!s.depth) {
                    return -3;
                }
            }
            MTLTextureDescriptor *d = [MTLTextureDescriptor new];
            d.textureType = layers > 1 ? MTLTextureType2DMultisampleArray
                                       : MTLTextureType2DMultisample;
            d.arrayLength = layers;
            d.width = width;
            d.height = height;
            d.sampleCount = samples;
            d.storageMode = MTLStorageModePrivate;
            d.usage = MTLTextureUsageRenderTarget | MTLTextureUsageShaderRead |
                      MTLTextureUsagePixelFormatView;
            d.pixelFormat = unit          ? native_color_format(format)
                            : format == 8 ? MTLPixelFormatDepth16Unorm
                                          : MTLPixelFormatDepth32Float;
            id<MTLTexture> texture = [r->device newTextureWithDescriptor:d];
            if (!texture) {
                return -3;
            }
            if (unit) {
                s.texture = texture;
            } else {
                s.depthTexture = texture;
            }
            if (stencil) {
                d.pixelFormat = MTLPixelFormatStencil8;
                s.stencilTexture = [r->device newTextureWithDescriptor:d];
                if (!s.stencilTexture) {
                    return -3;
                }
            }
            bytes = s.texture.allocatedSize + s.depthTexture.allocatedSize +
                    s.stencilTexture.allocatedSize + s.depth.length;
            reserved = reserve_image(r, sid, old.bytes, bytes);
            if (reserved) {
                return reserved;
            }
            s.bytes = bytes;
            MTLRenderPassDescriptor *pass =
                [MTLRenderPassDescriptor renderPassDescriptor];
            multisample_positions(r, pass, s.samples, YES);
            pass.colorAttachments[0].texture = s.texture;
            pass.colorAttachments[0].loadAction = MTLLoadActionClear;
            pass.colorAttachments[0].storeAction = MTLStoreActionStore;
            pass.colorAttachments[0].clearColor =
                MTLClearColorMake(0, 0, 0, format == 1 || format == 4 ? 1 : 0);
            pass.depthAttachment.texture = s.depthTexture;
            pass.depthAttachment.loadAction = MTLLoadActionClear;
            pass.depthAttachment.storeAction = MTLStoreActionStore;
            pass.depthAttachment.clearDepth =
                format == 7 ? thufur_depth32_encode(0) : 0;
            pass.stencilAttachment.texture = s.stencilTexture;
            pass.stencilAttachment.loadAction = MTLLoadActionClear;
            pass.stencilAttachment.storeAction = MTLStoreActionStore;
            id<MTLCommandBuffer> command = ordered_command(r);
            for (unsigned layer = 0; layer < layers; layer++) {
                pass.colorAttachments[0].slice = layer;
                pass.depthAttachment.slice = layer;
                pass.stencilAttachment.slice = layer;
                id<MTLRenderCommandEncoder> encoder =
                    [command renderCommandEncoderWithDescriptor:pass];
                if (!encoder) {
                    return -4;
                }
                [encoder endEncoding];
            }
            if (submit_batched(r, command)) {
                return -4;
            }
            discard_derived(r, old);
            retire_resource(r, old.bytes, last);
            resident_storage(r, sid, old.bytes, bytes);
            r->surfaces[sid] = s;
            r->bytes = r->bytes - old.bytes + bytes;
            return 0;
        }
    }
}

int multisample_library(MetalContext *r)
{
    if (!r->multisampleLibrary) {
        r->multisampleLibrary =
            builtin_library(r->device, @(multisample_source), "multisample");
    }
    return r->multisampleLibrary ? 0 : -4;
}

int multisample_depth_prepare(MetalContext *r, MetalSurface *s)
{
    if (!s.depthTexture || s.samples <= 1 || s.format == 7) {
        return -1;
    }
    uint64_t texels = (uint64_t)s.width * s.height * s.volume * s.samples;
    if (multisample_library(r)) {
        return -4;
    }
    id<MTLRenderPipelineState> pipeline =
        r->multisampleDepthCopies[@(s.samples)];
    if (!pipeline) {
        MTLRenderPipelineDescriptor *d = [MTLRenderPipelineDescriptor new];
        d.vertexFunction =
            [r->multisampleLibrary newFunctionWithName:@"multisample_vertex"];
        d.fragmentFunction = [r->multisampleLibrary
            newFunctionWithName:@"multisample_depth_sample"];
        d.colorAttachments[0].pixelFormat = MTLPixelFormatR32Float;
        d.rasterSampleCount = s.samples;
        NSError *error = nil;
        pipeline = render_pipeline(r, d, &error);
        if (!pipeline) {
            return -4;
        }
        r->multisampleDepthCopies[@(s.samples)] = pipeline;
    }
    if (!s.sampledDepth) {
        int status = reserve_working(r, texels * 4);
        if (status) {
            return status;
        }
        MTLTextureDescriptor *d = [MTLTextureDescriptor new];
        d.pixelFormat = MTLPixelFormatR32Float;
        d.textureType = s.kind == THUFUR_TEXTURE_2D_ARRAY
                            ? MTLTextureType2DMultisampleArray
                            : MTLTextureType2DMultisample;
        d.width = s.width;
        d.height = s.height;
        d.arrayLength = s.volume;
        d.sampleCount = s.samples;
        d.storageMode = MTLStorageModePrivate;
        d.usage = MTLTextureUsageShaderRead | MTLTextureUsageRenderTarget |
                  MTLTextureUsagePixelFormatView;
        id<MTLTexture> texture = [r->device newTextureWithDescriptor:d];
        if (!texture) {
            return -3;
        }
        status = reserve_working(r, texture.allocatedSize);
        if (status) {
            return status;
        }
        s.sampledDepth = texture;
        s.depthCopy = add_derived(r, s, 0, texture, texture.allocatedSize);
    }
    touch_derived(r, s.depthCopy, nil);
    flush_render(r);
    id<MTLCommandBuffer> command = ordered_command(r);
    MTLRenderPassDescriptor *pass =
        [MTLRenderPassDescriptor renderPassDescriptor];
    multisample_positions(r, pass, s.samples, YES);
    pass.colorAttachments[0].texture = s.sampledDepth;
    pass.colorAttachments[0].loadAction = MTLLoadActionDontCare;
    pass.colorAttachments[0].storeAction = MTLStoreActionStore;
    for (unsigned layer = 0; layer < s.volume; layer++) {
        MetalSurface *source = depth_view(s, layer, 0, 0);
        pass.colorAttachments[0].slice = layer;
        id<MTLRenderCommandEncoder> encoder =
            [command renderCommandEncoderWithDescriptor:pass];
        if (!encoder || !source.depthTexture) {
            [encoder endEncoding];
            return -3;
        }
        [encoder setRenderPipelineState:pipeline];
        [encoder setFragmentTexture:source.depthTexture atIndex:0];
        uint32_t format = s.format;
        [encoder setFragmentBytes:&format length:sizeof(format) atIndex:0];
        [encoder drawPrimitives:MTLPrimitiveTypeTriangle
                    vertexStart:0
                    vertexCount:3];
        [encoder endEncoding];
    }
    int result = submit_batched(r, command);
    if (!result) {
        touch_derived(r, s.depthCopy, command);
        s.depthPrepared = YES;
        s.depthSamplingMode = 2;
        s.depthCompare = 0;
    }
    return result;
}

static int read_programs(MetalContext *r)
{
    if (multisample_library(r)) {
        return -4;
    }
    for (NSString *name in @[
             @"multisample_color_read", @"multisample_depth_read",
             @"multisample_stencil_read"
         ]) {
        if (!r->multisampleReads[name]) {
            NSError *error = nil;
            id<MTLComputePipelineState> program = compute_state(
                r, [r->multisampleLibrary newFunctionWithName:name], &error);
            if (!program) {
                return -4;
            }
            r->multisampleReads[name] = program;
        }
    }
    return 0;
}

static int read_plane(id<MTLComputePipelineState> program,
                      id<MTLCommandBuffer> command, id<MTLTexture> texture,
                      id<MTLBuffer> buffer, uint32_t bits, uint32_t first_row,
                      uint32_t rows)
{
    if (!program) {
        return -4;
    }
    id<MTLComputeCommandEncoder> encoder = [command computeCommandEncoder];
    profile_name(encoder, "multisample");
    if (!encoder) {
        return -4;
    }
    [encoder setComputePipelineState:program];
    [encoder setTexture:texture atIndex:0];
    [encoder setBuffer:buffer offset:0 atIndex:0];
    if (bits) {
        [encoder setBytes:&bits length:sizeof(bits) atIndex:1];
    }
    [encoder setBytes:&first_row length:sizeof(first_row) atIndex:2];
    [encoder dispatchThreads:MTLSizeMake(texture.width, rows, 1)
        threadsPerThreadgroup:MTLSizeMake(8, 8, 1)];
    [encoder endEncoding];
    return 0;
}

/* Completed sources are immutable and pinned by the caller. This path uses
 * captured pipelines and a separate queue without entering the renderer. */
int multisample_read(MetalSurface *s, NSDictionary *programs,
                     id<MTLCommandQueue> queue, id<MTLBuffer> scratch,
                     uint32_t layer, uint32_t first_row, uint32_t rows,
                     void *pixels, size_t bytes)
{
    uint32_t color_unit = thufur_render_unit(s.format);
    uint32_t unit = color_unit ?: thufur_depth_unit(s.format);
    uint32_t native_unit = color_unit ?: s.format == 61 ? 8 : 4;
    if (!s || s.samples <= 1 || layer >= s.volume || !rows ||
        first_row >= s.height || rows > s.height - first_row || !pixels ||
        !queue || !unit ||
        bytes != (uint64_t)s.width * rows * s.samples * unit) {
        return -1;
    }
    id<MTLTexture> source = s.texture ?: s.depthTexture;
    MTLPixelFormat raw = !color_unit       ? source.pixelFormat
                         : color_unit == 1 ? MTLPixelFormatR8Uint
                         : color_unit == 2 ? MTLPixelFormatR16Uint
                         : color_unit == 4 ? MTLPixelFormatR32Uint
                         : color_unit == 8 ? MTLPixelFormatRG32Uint
                                           : MTLPixelFormatRGBA32Uint;
    id<MTLTexture> texture =
        [source newTextureViewWithPixelFormat:raw
                                  textureType:MTLTextureType2DMultisample
                                       levels:NSMakeRange(0, 1)
                                       slices:NSMakeRange(layer, 1)];
    id<MTLTexture> stencil =
        s.stencilTexture
            ? [s.stencilTexture
                  newTextureViewWithPixelFormat:MTLPixelFormatStencil8
                                    textureType:MTLTextureType2DMultisample
                                         levels:NSMakeRange(0, 1)
                                         slices:NSMakeRange(layer, 1)]
            : nil;
    size_t row_bytes = (size_t)s.width * s.samples * unit;
    size_t native_row = (size_t)s.width * s.samples * native_unit;
    uint32_t capacity = scratch.length / native_row;
    if (!texture || (s.stencilTexture && !stencil) || !capacity) {
        return -3;
    }
    for (uint32_t at = 0; at < rows;) {
        uint32_t batch = MIN(rows - at, capacity);
        uint8_t *out = (uint8_t *)pixels + (size_t)at * row_bytes;
        size_t span = batch * row_bytes;
        const uint8_t *retained =
            s.format == 7
                ? (const uint8_t *)s.depth.bytes +
                      ((size_t)layer * s.height + first_row + at) * row_bytes
                : NULL;
        id<MTLCommandBuffer> command = new_command(queue, @"multisample");
        int result =
            read_plane(programs[s.texture ? @"multisample_color_read"
                                          : @"multisample_depth_read"],
                       command, texture, scratch,
                       s.texture ? s.format | color_unit << 16 : s.format,
                       first_row + at, batch);
        if (!result && stencil) {
            result =
                read_plane(programs[@"multisample_stencil_read"], command,
                           stencil, scratch, s.format, first_row + at, batch);
        }
        if (result) {
            return result;
        }
        [command commit];
        [command waitUntilCompleted];
        if (command.status != MTLCommandBufferStatusCompleted ||
            command.error) {
            return -4;
        }
        if (s.format == 7) {
            memcpy(out, retained, span);
            for (unsigned i = 0; i < s.samples; i++) {
                size_t offset = (size_t)i * s.width * batch;
                if (!thufur_depth32_unpack((const uint32_t *)scratch.contents +
                                               offset,
                                           s.width * 4, s.width, batch,
                                           (uint32_t *)out + offset)) {
                    return -4;
                }
            }
        } else if (s.format == 8 || s.format == 10) {
            for (size_t i = 0; i < span / 2; i += s.width) {
                if (!thufur_depth_pack((const uint32_t *)scratch.contents + i,
                                       out + i * 2, s.width * 2, s.width, 1,
                                       16)) {
                    return -4;
                }
            }
        } else {
            memcpy(out, scratch.contents, span);
        }
        at += batch;
    }
    return 0;
}

int multisample_state(MetalContext *r, MetalSurface *s, uint32_t layer,
                      uint32_t first_row, uint32_t rows, void *pixels,
                      size_t bytes, BOOL writing)
{
    MetalSurface *owner = s;
    if (!s || layer >= MAX(1u, s.volume) || !rows || first_row >= s.height ||
        rows > s.height - first_row) {
        return -1;
    }
    s = s.texture ? render_surface(s, layer, 0, s.format, 0)
                  : depth_view(s, layer, 0, 0);
    uint32_t unit = thufur_render_unit(s.format);
    uint32_t state_unit = unit ? unit : s.format == 61 ? 8 : 4;
    if (!s || s.samples <= 1 ||
        bytes != (uint64_t)s.width * rows * s.samples * state_unit) {
        return -1;
    }
    if (writing && (s.format == 8 || s.format == 10)) {
        const uint32_t *words = pixels;
        for (size_t i = 0; i < bytes / 4; i++) {
            if (words[i] > 65535) {
                return -1;
            }
        }
    }
    if (drain(r) || multisample_library(r)) {
        return -4;
    }
    id<MTLTexture> color = nil;
    if (s.texture) {
        /* Integer views preserve floating-point payloads and packed bits. */
        color = multisample_color(s);
        if (!color) {
            return -3;
        }
    }
    size_t raw_offset = ((size_t)layer * s.height + first_row) * s.width *
                        s.samples * state_unit;
    const void *initial = writing ? pixels : NULL;
    id<MTLBuffer> buffer =
        initial ? working_input(r, initial, bytes, MTLResourceStorageModeShared)
                : working_buffer(r, bytes, MTLResourceStorageModeShared);
    if (!buffer) {
        return -3;
    }
    if (writing && s.format == 7) {
        const uint32_t *words = pixels;
        float *codes = buffer.contents;
        for (size_t i = 0; i < bytes / 4; i++) {
            codes[i] = thufur_depth32_encode(words[i]);
        }
    }
    id<MTLCommandBuffer> command = ordered_command(r);
    if (!writing) {
        int result = read_plane(
            r->multisampleReads[s.texture ? @"multisample_color_read"
                                          : @"multisample_depth_read"],
            command, color ?: s.depthTexture, buffer,
            s.texture ? s.format | unit << 16 : s.format, first_row, rows);
        if (!result && s.stencilTexture) {
            result = read_plane(
                r->multisampleReads[@"multisample_stencil_read"], command,
                s.stencilTexture, buffer, s.format, first_row, rows);
        }
        if (result) {
            return result;
        }
    } else {
        NSNumber *key = @(s.format | s.samples << 8);
        id<MTLRenderPipelineState> program = r->multisampleWrites[key];
        if (!program) {
            MTLRenderPipelineDescriptor *d = [MTLRenderPipelineDescriptor new];
            d.vertexFunction = [r->multisampleLibrary
                newFunctionWithName:@"multisample_vertex"];
            d.fragmentFunction = [r->multisampleLibrary
                newFunctionWithName:s.texture ? @"multisample_color_write"
                                    : s.format == 7 || s.format == 76
                                        ? @"multisample_depth32_write"
                                    : s.format == 8
                                        ? @"multisample_depth16_write"
                                    : s.stencilTexture
                                        ? @"multisample_stencil_write"
                                        : @"multisample_depth24_write"];
            d.colorAttachments[0].pixelFormat = color.pixelFormat;
            d.depthAttachmentPixelFormat = s.depthTexture.pixelFormat;
            d.stencilAttachmentPixelFormat = s.stencilTexture.pixelFormat;
            d.rasterSampleCount = s.samples;
            NSError *error = nil;
            program = render_pipeline(r, d, &error);
            if (!program) {
                metal_report(
                    THUFUR_REPORT_ERROR, error.description.UTF8String,
                    "Building the built-in multisample pipeline failed");
                return -4;
            }
            r->multisampleWrites[key] = program;
        }
        MTLRenderPassDescriptor *pass =
            [MTLRenderPassDescriptor renderPassDescriptor];
        MTLLoadAction load = first_row || rows != s.height
                                 ? MTLLoadActionLoad
                                 : MTLLoadActionDontCare;
        multisample_positions(r, pass, s.samples, YES);
        pass.colorAttachments[0].texture = color;
        pass.colorAttachments[0].loadAction = load;
        pass.colorAttachments[0].storeAction = MTLStoreActionStore;
        pass.depthAttachment.texture = s.depthTexture;
        pass.depthAttachment.loadAction = load;
        pass.depthAttachment.storeAction = MTLStoreActionStore;
        pass.stencilAttachment.texture = s.stencilTexture;
        pass.stencilAttachment.loadAction = load;
        pass.stencilAttachment.storeAction = MTLStoreActionStore;
        id<MTLRenderCommandEncoder> encoder =
            [command renderCommandEncoderWithDescriptor:pass];
        if (!encoder) {
            return -4;
        }
        [encoder setRenderPipelineState:program];
        ThufurDepthStencilState ds = {.depth_enable = 1,
                                      .depth_write = 1,
                                      .depth_func = 8,
                                      .stencil_enable = s.stencilTexture != nil,
                                      .stencil_func = 8,
                                      .read_mask = 255,
                                      .write_mask = 255,
                                      .fail = 3,
                                      .depth_fail = 3,
                                      .pass = 3};
        if (s.depthTexture) {
            id<MTLDepthStencilState> state = depth_state(r, &ds);
            if (!state) {
                [encoder endEncoding];
                return -3;
            }
            [encoder setDepthStencilState:state];
        }
        uint32_t extent[] = {s.width, s.samples, s.format, unit, first_row};
        [encoder setScissorRect:(MTLScissorRect){0, first_row, s.width, rows}];
        [encoder setFragmentBytes:extent length:sizeof(extent) atIndex:0];
        [encoder setFragmentBuffer:buffer offset:0 atIndex:1];
        [encoder drawPrimitives:MTLPrimitiveTypeTriangle
                    vertexStart:0
                    vertexCount:3];
        [encoder endEncoding];
    }
    if (finish(r, command)) {
        return -4;
    }
    if (!writing) {
        if (s.format == 7) {
            memcpy(pixels, (const uint8_t *)owner.depth.bytes + raw_offset,
                   bytes);
            // Decode bounded chunks of the contiguous pixel/sample stream.
            size_t chunk = (size_t)s.width * rows;
            for (unsigned i = 0; i < s.samples; i++) {
                if (!thufur_depth32_unpack((const uint32_t *)buffer.contents +
                                               i * chunk,
                                           (size_t)s.width * 4, s.width, rows,
                                           (uint32_t *)pixels + i * chunk)) {
                    return -4;
                }
            }
            return 0;
        }
        memcpy(pixels, buffer.contents, bytes);
    } else if (s.format == 7) {
        memcpy((uint8_t *)owner.depth.mutableBytes + raw_offset, pixels, bytes);
    }
    return 0;
}

int multisample_transfer(void *opaque, uint32_t sid, uint32_t layer,
                         uint32_t first_row, uint32_t rows, void *pixels,
                         size_t bytes, uint32_t writing)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        if (!r || sid >= IMAGE_IDS || !pixels || writing > 1) {
            return -1;
        }
        @synchronized(context_lock(r)) {
            MetalSurface *s = surface_at(r, sid);
            if (!s || s.samples <= 1 || layer >= s.volume || !rows ||
                first_row >= s.height || rows > s.height - first_row) {
                return -1;
            }
            if (s.format != 8 && s.format != 10) {
                return multisample_state(r, s, layer, first_row, rows, pixels,
                                         bytes, writing);
            }
            uint32_t width = s.width * s.samples;
            if (bytes != (uint64_t)width * rows * 2) {
                return -1;
            }
            NSMutableData *words = working_data(r, bytes * 2);
            if (!words) {
                return -3;
            }
            for (size_t at = 0; writing && at < bytes / 2; at += s.width) {
                if (!thufur_depth_unpack((const uint8_t *)pixels + at * 2,
                                         s.width * 2, s.width, 1, 16,
                                         (uint32_t *)words.mutableBytes + at)) {
                    return -1;
                }
            }
            int result =
                multisample_state(r, s, layer, first_row, rows,
                                  words.mutableBytes, words.length, writing);
            for (size_t at = 0; !result && !writing && at < bytes / 2;
                 at += s.width) {
                if (!thufur_depth_pack((const uint32_t *)words.bytes + at,
                                       (uint8_t *)pixels + at * 2, s.width * 2,
                                       s.width, 1, 16)) {
                    return -4;
                }
            }
            return result;
        }
    }
}

__attribute__((visibility("default"))) const ThufurSVGAMultisample *
thufur_svga3d_multisample(void)
{
    static const ThufurSVGAMultisample api = {
        sizeof(api),          counts,           multisample_define,
        multisample_transfer, multisample_copy, multisample_resolve};
    return &api;
}
