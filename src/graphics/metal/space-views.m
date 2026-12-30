#include "spaces-internal.h"

static MTLPixelFormat srgb_view_format(uint32_t format)
{
    switch (format) {
    case 69:
        return MTLPixelFormatRGBA8Unorm_sRGB;
    case 115:
    case 117:
        return MTLPixelFormatBGRA8Unorm_sRGB;
    case 102:
        return MTLPixelFormatBC1_RGBA_sRGB;
    case 104:
        return MTLPixelFormatBC2_RGBA_sRGB;
    case 106:
        return MTLPixelFormatBC3_RGBA_sRGB;
    case 151:
        return MTLPixelFormatBC7_RGBAUnorm_sRGB;
    default:
        return MTLPixelFormatInvalid;
    }
}

static MTLPixelFormat color_view_format(uint32_t format)
{
    return srgb_view_format(format)
               ?: native_color_format(thufur_surface_storage_format(format));
}

/* What read-write texture tier 2 lets a shader read and write in place. */
static BOOL read_write_format(MTLPixelFormat format)
{
    switch (format) {
    case MTLPixelFormatRGBA32Float:
    case MTLPixelFormatRGBA32Uint:
    case MTLPixelFormatRGBA32Sint:
    case MTLPixelFormatRGBA16Float:
    case MTLPixelFormatRGBA16Uint:
    case MTLPixelFormatRGBA16Sint:
    case MTLPixelFormatRGBA8Unorm:
    case MTLPixelFormatRGBA8Uint:
    case MTLPixelFormatRGBA8Sint:
    case MTLPixelFormatR32Float:
    case MTLPixelFormatR32Uint:
    case MTLPixelFormatR32Sint:
    case MTLPixelFormatR16Float:
    case MTLPixelFormatR16Uint:
    case MTLPixelFormatR16Sint:
    case MTLPixelFormatR8Unorm:
    case MTLPixelFormatR8Uint:
    case MTLPixelFormatR8Sint:
        return YES;
    default:
        return NO;
    }
}

uint64_t format_features(void *opaque, uint32_t format)
{
    MetalContext *r = (__bridge MetalContext *)opaque;
    uint32_t storage = thufur_surface_storage_format(format);
    /* Widened storage keeps neither the format's tiles nor its texels. */
    if (thufur_texel_unit(storage) != thufur_texel_storage_unit(storage)) {
        return 0;
    }
    uint64_t features = 0;
    if (!thufur_depth_unit(format) &&
        r->device.readWriteTextureSupport == MTLReadWriteTextureTier2 &&
        read_write_format(color_view_format(format))) {
        features |= THUFUR_EXT_FORMAT_STORAGE;
    }
    if (sparse_format(format)) {
        features |= THUFUR_EXT_FORMAT_SPARSE;
    }
    return features;
}

/* The class of formats Metal lets a view reinterpret a color format as: its
 * bytes per pixel, uncompressed, or for a block-compressed format its BC
 * number, whose sRGB, signed and unsigned forms share it. Zero for any
 * other format, which no view may name. */
static uint32_t view_class(MTLPixelFormat format)
{
    switch (format) {
    case MTLPixelFormatA8Unorm:
    case MTLPixelFormatR8Unorm:
    case MTLPixelFormatR8Snorm:
    case MTLPixelFormatR8Uint:
    case MTLPixelFormatR8Sint:
        return 1;
    case MTLPixelFormatR16Unorm:
    case MTLPixelFormatR16Snorm:
    case MTLPixelFormatR16Uint:
    case MTLPixelFormatR16Sint:
    case MTLPixelFormatR16Float:
    case MTLPixelFormatRG8Unorm:
    case MTLPixelFormatRG8Snorm:
    case MTLPixelFormatRG8Uint:
    case MTLPixelFormatRG8Sint:
    case MTLPixelFormatB5G6R5Unorm:
    case MTLPixelFormatA1BGR5Unorm:
    case MTLPixelFormatABGR4Unorm:
    case MTLPixelFormatBGR5A1Unorm:
        return 2;
    case MTLPixelFormatR32Uint:
    case MTLPixelFormatR32Sint:
    case MTLPixelFormatR32Float:
    case MTLPixelFormatRG16Unorm:
    case MTLPixelFormatRG16Snorm:
    case MTLPixelFormatRG16Uint:
    case MTLPixelFormatRG16Sint:
    case MTLPixelFormatRG16Float:
    case MTLPixelFormatRGBA8Unorm:
    case MTLPixelFormatRGBA8Unorm_sRGB:
    case MTLPixelFormatRGBA8Snorm:
    case MTLPixelFormatRGBA8Uint:
    case MTLPixelFormatRGBA8Sint:
    case MTLPixelFormatBGRA8Unorm:
    case MTLPixelFormatBGRA8Unorm_sRGB:
    case MTLPixelFormatRGB10A2Unorm:
    case MTLPixelFormatRGB10A2Uint:
    case MTLPixelFormatRG11B10Float:
    case MTLPixelFormatRGB9E5Float:
    case MTLPixelFormatBGR10A2Unorm:
        return 4;
    case MTLPixelFormatRG32Uint:
    case MTLPixelFormatRG32Sint:
    case MTLPixelFormatRG32Float:
    case MTLPixelFormatRGBA16Unorm:
    case MTLPixelFormatRGBA16Snorm:
    case MTLPixelFormatRGBA16Uint:
    case MTLPixelFormatRGBA16Sint:
    case MTLPixelFormatRGBA16Float:
        return 8;
    case MTLPixelFormatRGBA32Uint:
    case MTLPixelFormatRGBA32Sint:
    case MTLPixelFormatRGBA32Float:
        return 16;
    case MTLPixelFormatBC1_RGBA:
    case MTLPixelFormatBC1_RGBA_sRGB:
        return 0x101;
    case MTLPixelFormatBC2_RGBA:
    case MTLPixelFormatBC2_RGBA_sRGB:
        return 0x102;
    case MTLPixelFormatBC3_RGBA:
    case MTLPixelFormatBC3_RGBA_sRGB:
        return 0x103;
    case MTLPixelFormatBC4_RUnorm:
    case MTLPixelFormatBC4_RSnorm:
        return 0x104;
    case MTLPixelFormatBC5_RGUnorm:
    case MTLPixelFormatBC5_RGSnorm:
        return 0x105;
    case MTLPixelFormatBC6H_RGBFloat:
    case MTLPixelFormatBC6H_RGBUfloat:
        return 0x106;
    case MTLPixelFormatBC7_RGBAUnorm:
    case MTLPixelFormatBC7_RGBAUnorm_sRGB:
        return 0x107;
    default:
        return 0;
    }
}

static MTLTextureSwizzleChannels mapped_channels(MTLTextureSwizzleChannels base,
                                                 uint32_t mapping)
{
    const MTLTextureSwizzle from[6] = {base.red,
                                       base.green,
                                       base.blue,
                                       base.alpha,
                                       MTLTextureSwizzleZero,
                                       MTLTextureSwizzleOne};
    return MTLTextureSwizzleChannelsMake(
        from[mapping & 7], from[mapping >> 3 & 7], from[mapping >> 6 & 7],
        from[mapping >> 9 & 7]);
}

/* The table doubles, keeping the indices descriptors already hold. */
API_AVAILABLE(macos(26.4))
static BOOL views_reserve(MetalContext *r, MetalSpace *space, uint32_t index)
{
    if (index < space->viewCapacity) {
        return YES;
    }
    uint32_t capacity = space->viewCapacity;
    while (capacity <= index) {
        capacity *= 2;
    }
    id<MTLBuffer> ids =
        [r->device newBufferWithLength:capacity * sizeof(MTLResourceID)
                               options:MTLResourceStorageModeShared];
    id<MTLBuffer> params =
        [r->device newBufferWithLength:capacity * sizeof(DXResourceParams)
                               options:MTLResourceStorageModeShared];
    if (!ids || !params) {
        return NO;
    }
    memcpy(ids.contents, space.viewIDs.contents,
           space->viewCapacity * sizeof(MTLResourceID));
    memcpy(params.contents, space.viewParams.contents,
           space->viewCapacity * sizeof(DXResourceParams));
    if (!space.retired) {
        space.retired = [NSMutableArray array];
    }
    [space.retired addObjectsFromArray:@[ space.viewIDs, space.viewParams ]];
    space.viewIDs = ids;
    space.viewParams = params;
    space->viewCapacity = capacity;
    [space.residency addAllocation:ids];
    [space.residency addAllocation:params];
    [space.residency commit];
    return YES;
}

/* The texture type of a shape, as the protocol's view_class numbers it. */
static BOOL texture_type(uint32_t shape, MTLTextureType *type)
{
    static const MTLTextureType types[] = {
        MTLTextureType2D,
        MTLTextureType2DArray,
        MTLTextureType3D,
        MTLTextureType2DMultisample,
        MTLTextureType2DMultisampleArray,
    };
    if (shape >= sizeof(types) / sizeof(types[0])) {
        return NO;
    }
    *type = types[shape];
    return YES;
}

int space_view(void *opaque, void *handle, uint32_t index,
               const ThufurSpaceView *view)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        MetalSpace *space = (__bridge MetalSpace *)handle;
        if (@available(macOS 26.4, *)) {
            @synchronized(context_lock(r)) {
                id<MTLTexture> previous = space.views[@(index)];
                if (!view) {
                    if (previous) {
                        ((MTLResourceID *)space.viewIDs.contents)[index] =
                            (MTLResourceID){0};
                        ((DXResourceParams *)space.viewParams.contents)[index] =
                            (DXResourceParams){0};
                        [space.residency removeAllocation:previous];
                        [space.residency commit];
                        [space.views removeObjectForKey:@(index)];
                    }
                    return 0;
                }
                if (!views_reserve(r, space, index)) {
                    fprintf(
                        stderr,
                        "thufur_metal view_reject index=%u reason=reserve\n",
                        index);
                    return -3;
                }
                MetalSurface *surface = surface_at(r, view->slot);
                id<MTLTexture> texture = view->plane
                                             ? surface.stencilTexture
                                             : surface.depthTexture
                                                   ?: surface.texture;
                if (!texture) {
                    fprintf(stderr,
                            "thufur_metal view_reject index=%u slot=%u "
                            "reason=texture\n",
                            index, view->slot);
                    return -1;
                }
                MTLTextureType type;
                if (!texture_type(view->dimension, &type)) {
                    fprintf(stderr,
                            "thufur_metal view_reject index=%u reason=shape\n",
                            index);
                    return -1;
                }
                MTLTextureViewDescriptor *d = [MTLTextureViewDescriptor new];
                /* A volume's first layer is a UAV's first W slice, which
                 * its shader adds to Z beside the W slice count, so Metal
                 * views the whole volume. */
                BOOL volume = type == MTLTextureType3D;
                if (volume && (view->first_mip >= texture.mipmapLevelCount ||
                               (uint64_t)view->first_layer + view->params[1] >
                                   MAX(texture.depth >> view->first_mip, 1u))) {
                    fprintf(stderr,
                            "thufur_metal view_reject index=%u reason=volume\n",
                            index);
                    return -1;
                }
                d.textureType = type;
                d.levelRange = NSMakeRange(view->first_mip, view->mips);
                d.sliceRange =
                    volume ? NSMakeRange(0, 1)
                           : NSMakeRange(view->first_layer, view->layers);
                if (view->plane) {
                    d.pixelFormat = MTLPixelFormatStencil8;
                    d.swizzle = MTLTextureSwizzleChannelsMake(
                        MTLTextureSwizzleZero, MTLTextureSwizzleRed,
                        MTLTextureSwizzleZero, MTLTextureSwizzleOne);
                } else if (surface.depthTexture) {
                    d.pixelFormat = surface.depthTexture.pixelFormat;
                    d.swizzle = MTLTextureSwizzleChannelsMake(
                        MTLTextureSwizzleRed, MTLTextureSwizzleZero,
                        MTLTextureSwizzleZero, MTLTextureSwizzleOne);
                } else {
                    d.pixelFormat = color_view_format(view->format);
                    d.swizzle = MTLTextureSwizzleChannelsMake(
                        MTLTextureSwizzleRed, MTLTextureSwizzleGreen,
                        MTLTextureSwizzleBlue, MTLTextureSwizzleAlpha);
                    /* A guest names any format; Metal views a texture only
                     * as its own format or one of its class. */
                    uint32_t wanted = view_class(d.pixelFormat);
                    if (d.pixelFormat != texture.pixelFormat &&
                        (!wanted ||
                         wanted != view_class(texture.pixelFormat))) {
                        fprintf(stderr,
                                "thufur_metal view_reject index=%u "
                                "format=%u surface=%u texture=%lu "
                                "view=%lu\n",
                                index, view->format, surface.format,
                                (unsigned long)texture.pixelFormat,
                                (unsigned long)d.pixelFormat);
                        return -1;
                    }
                }
                d.swizzle = mapped_channels(d.swizzle, view->mapping);
                /* These IDs are read indirectly by render and compute
                 * encoders. Keep the exact views resident, including views
                 * of kernel surfaces outside the placement heap. */
                id<MTLTexture> made = [texture newTextureViewWithDescriptor:d];
                if (!made) {
                    return -3;
                }
                if (previous) {
                    [space.residency removeAllocation:previous];
                }
                [space.residency addAllocation:made];
                [space.residency commit];
                space.views[@(index)] = made;
                ((MTLResourceID *)space.viewIDs.contents)[index] =
                    made.gpuResourceID;
                /* As a D3D11 stage's table describes its views: by the
                 * format's storage, which an alias such as A8_UNORM or an
                 * sRGB view shares, so only a format without alpha reads
                 * it as one, and only where the mapping's alpha is that
                 * channel: Mesa's luminance-alpha views of R8G8 take it from
                 * green. */
                uint32_t storage = thufur_surface_storage_format(view->format);
                BOOL missing = !(thufur_texel_channels(storage) & 8) &&
                               (view->mapping >> 9 & 7) == 3;
                DXResourceParams params = {
                    .flags = 1 | (missing ? 2 : 0) | (storage == 29 ? 4 : 0) |
                             (texture.sampleCount > 1 ? 16 : 0),
                    .elements = view->params[1] ? view->params[1]
                                                : (uint32_t)texture.sampleCount,
                    .shadow = thufur_comparison_precision(view->format) << 25,
                    .reserved = view->params[0]};
                ((DXResourceParams *)space.viewParams.contents)[index] = params;
                return 0;
            }
        }
        return -1;
    }
}

int space_sampler(void *opaque, void *handle, uint32_t index,
                  const ThufurSM5Sampler *sampler)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        MetalSpace *space = (__bridge MetalSpace *)handle;
        if (index >= SAMPLER_TABLE) {
            return -1;
        }
        @synchronized(context_lock(r)) {
            id<MTLSamplerState> state = sampler_state(
                r, sampler->min, sampler->mag, sampler->u, sampler->v,
                sampler->w, sampler->mip, sampler->anisotropy, 0,
                sampler->min_lod, sampler->max_lod, sampler->reduction, 0);
            if (!state) {
                return -1;
            }
            DXSamplerParams params = {
                .state = {0, sampler->mag, sampler->u, sampler->v},
                .bias = sampler->lod_bias,
                .addressW = sampler->w,
                .shadow = sampler->min | sampler->anisotropy << 8 |
                          sampler->mip << 17 | sampler->compare << 20 |
                          (sampler->flags & 1) << 28,
                .minLod = sampler->min_lod,
                .maxLod = sampler->max_lod,
                .anisotropy = sampler->anisotropy};
            while (space.samplers.count <= index) {
                [space.samplers addObject:state];
            }
            space.samplers[index] = state;
            ((MTLResourceID *)space.samplerIDs.contents)[index] =
                state.gpuResourceID;
            SamplerParams *written =
                &((SamplerParams *)space.samplerParams.contents)[index];
            written->state = params;
            memcpy(written->border, sampler->border, sizeof(written->border));
            return 0;
        }
    }
}

void space_root(void *opaque, void *handle, ThufurRootBlock *block)
{
    (void)opaque;
    MetalSpace *space = (__bridge MetalSpace *)handle;
    block->windows = space.table.gpuAddress;
    block->views = space.viewIDs.gpuAddress;
    block->view_params = space.viewParams.gpuAddress;
    block->samplers = space.samplerIDs.gpuAddress;
    block->sampler_params = space.samplerParams.gpuAddress;
    block->locks = space.locks.gpuAddress;
    block->window_bits = space->windowBits;
    block->window_count = space->windowCount;
    block->view_count = space->viewCapacity;
}

MetalDXTable *space_root_table(MetalContext *r, const ThufurRootBlock *block)
{
    NSUInteger offset = 0;
    id<MTLBuffer> buffer = table_space(r, sizeof(*block), &offset);
    if (!buffer) {
        return nil;
    }
    ThufurRootBlock *written =
        (ThufurRootBlock *)((uint8_t *)buffer.contents + offset);
    *written = *block;
    written->self_ = buffer.gpuAddress + offset;
    MetalDXTable *table = [MetalDXTable new];
    table.buffer = buffer;
    table.bufferOffset = offset;
    return table;
}
