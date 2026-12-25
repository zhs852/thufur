#include "internal.h"
#include "thufur/pixels.h"
#include "thufur/guest.h"
MTLPixelFormat native_color_format(uint32_t format)
{
    if (thufur_texel_unit(format) != thufur_texel_storage_unit(format)) {
        uint32_t type = thufur_texel_type(format);
        return type == 1   ? MTLPixelFormatRGBA32Uint
               : type == 2 ? MTLPixelFormatRGBA32Sint
                           : MTLPixelFormatRGBA32Float;
    }
    static const MTLPixelFormat formats[] = {
        [1] = MTLPixelFormatBGRA8Unorm,
        [2] = MTLPixelFormatBGRA8Unorm,
        [3] = MTLPixelFormatB5G6R5Unorm,
        [4] = MTLPixelFormatBGR5A1Unorm,
        [5] = MTLPixelFormatBGR5A1Unorm,
        [6] = MTLPixelFormatABGR4Unorm,
        [13] = MTLPixelFormatR16Unorm,
        [14] = MTLPixelFormatRG8Unorm,
        [15] = MTLPixelFormatBC1_RGBA,
        [16] = MTLPixelFormatBC2_RGBA,
        [17] = MTLPixelFormatBC2_RGBA,
        [18] = MTLPixelFormatBC3_RGBA,
        [19] = MTLPixelFormatBC3_RGBA,
        [20] = MTLPixelFormatRG8Snorm,
        [24] = MTLPixelFormatRGBA16Float,
        [25] = MTLPixelFormatRGBA32Float,
        [26] = MTLPixelFormatBGR10A2Unorm,
        [27] = MTLPixelFormatRG8Snorm,
        [28] = MTLPixelFormatRGBA8Snorm,
        [29] = MTLPixelFormatRG8Snorm,
        [32] = MTLPixelFormatA8Unorm,
        [33] = MTLPixelFormatR16Float,
        [34] = MTLPixelFormatR32Float,
        [35] = MTLPixelFormatRG16Float,
        [36] = MTLPixelFormatRG32Float,
        [39] = MTLPixelFormatRG16Snorm,
        [40] = MTLPixelFormatRG16Unorm,
        [41] = MTLPixelFormatRGBA16Unorm,
        [55] = MTLPixelFormatRGBA16Snorm,
        [47] = MTLPixelFormatRGBA32Uint,
        [48] = MTLPixelFormatRGBA32Sint,
        [54] = MTLPixelFormatRGBA16Uint,
        [56] = MTLPixelFormatRGBA16Sint,
        [58] = MTLPixelFormatRG32Uint,
        [59] = MTLPixelFormatRG32Sint,
        [65] = MTLPixelFormatRGB10A2Uint,
        [70] = MTLPixelFormatRGBA8Uint,
        [71] = MTLPixelFormatRGBA8Sint,
        [73] = MTLPixelFormatRG16Uint,
        [74] = MTLPixelFormatRG16Sint,
        [77] = MTLPixelFormatR32Uint,
        [78] = MTLPixelFormatR32Sint,
        [85] = MTLPixelFormatRG8Uint,
        [86] = MTLPixelFormatRG8Sint,
        [89] = MTLPixelFormatR16Uint,
        [91] = MTLPixelFormatR16Sint,
        [94] = MTLPixelFormatR8Uint,
        [96] = MTLPixelFormatR8Sint,
        [66] = MTLPixelFormatRG11B10Float,
        [98] = MTLPixelFormatRGB9E5Float,
        [108] = MTLPixelFormatBC4_RUnorm,
        [109] = MTLPixelFormatBC4_RSnorm,
        [111] = MTLPixelFormatBC5_RGUnorm,
        [112] = MTLPixelFormatBC5_RGSnorm,
        [68] = MTLPixelFormatRGBA8Unorm,
        [84] = MTLPixelFormatRG8Unorm,
        [88] = MTLPixelFormatR16Unorm,
        [90] = MTLPixelFormatR16Snorm,
        [93] = MTLPixelFormatR8Unorm,
        [95] = MTLPixelFormatR8Snorm,
        [126] = MTLPixelFormatRGB10A2Unorm,
        [127] = MTLPixelFormatRGBA8Snorm,
        [130] = MTLPixelFormatRG16Snorm,
        [132] = MTLPixelFormatRG8Snorm,
        [147] = MTLPixelFormatBC6H_RGBUfloat,
        [148] = MTLPixelFormatBC6H_RGBFloat,
        [150] = MTLPixelFormatBC7_RGBAUnorm,
    };
    return format < sizeof(formats) / sizeof(*formats) ? formats[format]
                                                       : MTLPixelFormatInvalid;
}
static id<MTLTexture> cube_sampling_view(id<MTLTexture> texture)
{
    if (texture.textureType != MTLTextureTypeCube) {
        return texture;
    }
    return [texture
        newTextureViewWithPixelFormat:texture.pixelFormat
                          textureType:MTLTextureType2DArray
                               levels:NSMakeRange(0, texture.mipmapLevelCount)
                               slices:NSMakeRange(0, 6)];
}
id<MTLTexture> sample_texture(MetalSurface *s)
{
    // D3D9 filters within the selected face; Metal cube sampling is seamless.
    if (s.kind == THUFUR_TEXTURE_CUBE) {
        if (!s.sampledCube) {
            s.sampledCube = cube_sampling_view(s.sampledDepth ?: s.texture);
        }
        return s.sampledCube;
    }
    return s.sampledDepth ?: s.texture;
}
static void allow_atomics(MTLTextureDescriptor *d)
{
    if (d.pixelFormat != MTLPixelFormatR32Uint &&
        d.pixelFormat != MTLPixelFormatR32Sint) {
        return;
    }
    d.usage |= MTLTextureUsageShaderAtomic;
    /* Cubes have no atomics before Apple10; shaders read an array anyway. */
    if (d.textureType == MTLTextureTypeCube) {
        d.textureType = MTLTextureType2DArray;
        d.arrayLength = 6;
    }
}
static MTLTextureDescriptor *
texture_descriptor(MetalSurface *s, MTLPixelFormat format, uint32_t levels)
{
    MTLTextureDescriptor *d = [MTLTextureDescriptor new];
    d.textureType = s.kind == THUFUR_TEXTURE_CUBE       ? MTLTextureTypeCube
                    : s.kind == THUFUR_TEXTURE_3D       ? MTLTextureType3D
                    : s.kind == THUFUR_TEXTURE_2D_ARRAY ? MTLTextureType2DArray
                                                        : MTLTextureType2D;
    d.pixelFormat = format;
    d.width = s.width;
    d.height = s.height;
    d.depth = s.kind == THUFUR_TEXTURE_2D_ARRAY ? 1 : s.volume;
    d.arrayLength = s.kind == THUFUR_TEXTURE_2D_ARRAY ? s.volume : 1;
    d.mipmapLevelCount = levels;
    d.storageMode = MTLStorageModeShared;
    d.usage = MTLTextureUsageShaderRead | MTLTextureUsagePixelFormatView;
    if (s.atomicViews || thufur_typed_uav_format(s.format)) {
        d.usage |= MTLTextureUsageShaderWrite;
    }
    allow_atomics(d);
    if (s.format == 13 || s.format == 14) {
        d.swizzle = MTLTextureSwizzleChannelsMake(
            MTLTextureSwizzleRed, MTLTextureSwizzleRed, MTLTextureSwizzleRed,
            s.format == 14 ? MTLTextureSwizzleGreen : MTLTextureSwizzleOne);
    }
    return d;
}
static id<MTLTexture> subresource_view(id<MTLTexture> texture,
                                       MTLTextureType type, NSRange levels,
                                       NSRange layers, MTLPixelFormat format)
{
    return texture ? [texture newTextureViewWithPixelFormat:format
                                                textureType:type
                                                     levels:levels
                                                     slices:layers]
                   : nil;
}

/* The typed view raw R32 storage keeps for everything but UAV atomics, which
 * share its bytes. An X8R8G8B8 surface reads its alpha as one. */
static id<MTLTexture> typed_view(MetalSurface *s, id<MTLTexture> storage,
                                 uint32_t levels)
{
    MTLPixelFormat format = native_color_format(s.format);
    if (s.format != 1) {
        return [storage newTextureViewWithPixelFormat:format];
    }
    return [storage
        newTextureViewWithPixelFormat:format
                          textureType:storage.textureType
                               levels:NSMakeRange(0, levels)
                               slices:NSMakeRange(0, thufur_texture_layers(
                                                         s.kind, s.volume))
                              swizzle:MTLTextureSwizzleChannelsMake(
                                          MTLTextureSwizzleRed,
                                          MTLTextureSwizzleGreen,
                                          MTLTextureSwizzleBlue,
                                          MTLTextureSwizzleOne)];
}

static id<MTLTexture> color_texture(MetalSurface *s, uint32_t format)
{
    if (s.format != 44) {
        return s.texture;
    }
    int plane = thufur_nv12_plane(format);
    return plane == 0 ? s.texture : plane == 1 ? s.chromaTexture : nil;
}

MetalSurface *image_plane(MetalSurface *s, uint32_t format)
{
    if (s.format != 44) {
        return s;
    }
    id<MTLTexture> texture = color_texture(s, format);
    if (!texture) {
        return nil;
    }
    // Borrow an owned plane without registering another allocation.
    MetalSurface *plane = [MetalSurface new];
    plane.texture = texture;
    plane.width = texture.width;
    plane.height = texture.height;
    plane.volume = s.volume;
    plane.kind = s.kind;
    plane.format = format;
    return plane;
}

MetalSurface *image_region_plane(MetalSurface *s, ThufurTransferPlan *plan,
                                 uint32_t count)
{
    if (s.format != 44) {
        return s;
    }
    if (!count || count > sizeof(plan->rects) / sizeof(*plan->rects) ||
        plan->surface_stride != s.width) {
        return nil;
    }
    uint64_t yBytes = (uint64_t)s.width * s.height;
    BOOL chroma = plan->rects[0].surface_offset >= yBytes;
    for (unsigned i = 0; i < count; i++) {
        if ((plan->rects[i].surface_offset >= yBytes) != chroma) {
            return nil;
        }
        plan->rects[i].surface_offset -= chroma ? yBytes : 0;
    }
    return image_plane(s, chroma ? 84 : 93);
}

static MetalSurface *texture_view(MetalSurface *s, uint32_t kind,
                                  ThufurTextureView range, uint32_t format,
                                  BOOL unordered)
{
    BOOL multisampled =
        kind == THUFUR_TEXTURE_2D_MS || kind == THUFUR_TEXTURE_2D_MS_ARRAY;
    if (multisampled != (s.samples > 1)) {
        return nil;
    }
    BOOL cubeArray = kind == THUFUR_TEXTURE_CUBE_ARRAY;
    uint32_t imageKind = cubeArray      ? THUFUR_TEXTURE_2D_ARRAY
                         : multisampled ? (kind == THUFUR_TEXTURE_2D_MS
                                               ? THUFUR_TEXTURE_2D
                                               : THUFUR_TEXTURE_2D_ARRAY)
                                        : kind;
    format = format ?: s.format;
    BOOL stencil =
        (format == 63 && s.format == 61) || (format == 82 && s.format == 80);
    BOOL raw32 =
        unordered && thufur_uav_cast_storage(s.format) &&
        (format == 34 || format == 77 || format == 78 || format == 131);
    if (format != s.format && !stencil &&
        ((!thufur_surface_view_compatible(s.format, format) && !raw32) ||
         s.sampledDepth)) {
        return nil;
    }
    if (!range.levels) {
        return imageKind == s.kind && format == s.format ? s : nil;
    }
    id<MTLTexture> source = stencil ? s.stencilTexture : s.sampledDepth ?: color_texture(s, format);
    if (raw32 && s.atomicViews) {
        // BGRX's alpha-one sampling swizzle must not reach writable raw views.
        while (source.parentTexture) {
            source = source.parentTexture;
        }
    }
    uint32_t layers = thufur_texture_layers(s.kind, s.volume);
    if (!source || range.first_level >= source.mipmapLevelCount ||
        range.levels > source.mipmapLevelCount - range.first_level ||
        range.first_layer >= layers || !range.layers ||
        range.layers > layers - range.first_layer ||
        ((imageKind == THUFUR_TEXTURE_3D) != (s.kind == THUFUR_TEXTURE_3D)) ||
        (imageKind == THUFUR_TEXTURE_2D && range.layers != 1) ||
        (imageKind == THUFUR_TEXTURE_CUBE &&
         (range.first_layer % 6 || range.layers != 6 || s.width != s.height ||
          (s.kind != THUFUR_TEXTURE_CUBE &&
           s.kind != THUFUR_TEXTURE_2D_ARRAY))) ||
        (cubeArray &&
         (s.width != s.height || range.first_layer % 6 || range.layers % 6)) ||
        imageKind < 2 || imageKind > 5) {
        return nil;
    }
    if (format == s.format && imageKind == s.kind && !range.first_level &&
        range.levels == source.mipmapLevelCount && !range.first_layer &&
        range.layers == layers) {
        return s;
    }
    MetalSurface *cached = s.samplingView;
    id<MTLTexture> srgb = format == s.format ? s.srgbTexture : nil;
    ThufurTextureView previous = s.samplingRange;
    if (cached && s.samplingKind == kind && s.samplingFormat == format &&
        !memcmp(&previous, &range, sizeof(range)) &&
        cached.texture.parentTexture == source &&
        cached.srgbTexture.parentTexture == srgb &&
        cached.borderMask.parentTexture == s.borderMask) {
        cached.depthCompare = stencil ? 0 : s.depthCompare;
        return cached;
    }
    MTLTextureType type =
        multisampled
            ? (kind == THUFUR_TEXTURE_2D_MS ? MTLTextureType2DMultisample
                                            : MTLTextureType2DMultisampleArray)
        : kind == THUFUR_TEXTURE_2D ? MTLTextureType2D
        : kind == THUFUR_TEXTURE_3D ? MTLTextureType3D
                                    : MTLTextureType2DArray;
    NSRange levels = NSMakeRange(range.first_level, range.levels);
    NSRange slices = NSMakeRange(range.first_layer, range.layers);
    MetalSurface *view = [MetalSurface new];
    MTLPixelFormat interpreted =
        format == s.format ? source.pixelFormat : native_color_format(format);
    if (stencil) {
        view.texture =
            [source newTextureViewWithPixelFormat:source.pixelFormat
                                      textureType:type
                                           levels:levels
                                           slices:slices
                                          swizzle:MTLTextureSwizzleChannelsMake(
                                                      MTLTextureSwizzleZero,
                                                      MTLTextureSwizzleRed,
                                                      MTLTextureSwizzleZero,
                                                      MTLTextureSwizzleOne)];
    } else if (format != s.format && thufur_texel_unit(format) == 12) {
        // Expanded RGB's stored alpha belongs to its original component type.
        view.texture =
            [source newTextureViewWithPixelFormat:interpreted
                                      textureType:type
                                           levels:levels
                                           slices:slices
                                          swizzle:MTLTextureSwizzleChannelsMake(
                                                      MTLTextureSwizzleRed,
                                                      MTLTextureSwizzleGreen,
                                                      MTLTextureSwizzleBlue,
                                                      MTLTextureSwizzleOne)];
    } else {
        view.texture =
            subresource_view(source, type, levels, slices, interpreted);
    }
    view.srgbTexture =
        subresource_view(srgb, type, levels, slices, srgb.pixelFormat);
    view.borderMask = subresource_view(s.borderMask, type, levels, slices,
                                       s.borderMask.pixelFormat);
    if (!view.texture || (srgb && !view.srgbTexture) ||
        (s.borderMask && !view.borderMask)) {
        return nil;
    }
    view.width = MAX(1u, source.width >> range.first_level);
    view.height = MAX(1u, source.height >> range.first_level);
    view.volume = imageKind == THUFUR_TEXTURE_2D_ARRAY ? range.layers
                  : kind == THUFUR_TEXTURE_3D
                      ? MAX(1u, s.volume >> range.first_level)
                      : 1;
    view.kind = imageKind;
    view.samples = s.samples;
    view.format = format;
    view.depthCompare = stencil ? 0 : s.depthCompare;
    s.samplingView = view;
    s.samplingRange = range;
    s.samplingKind = kind;
    s.samplingFormat = format;
    return view;
}

MetalSurface *sampling_view(MetalSurface *s, uint32_t kind,
                            ThufurTextureView range, uint32_t format)
{
    return texture_view(s, kind, range, format, NO);
}

MetalSurface *uav_view(MetalSurface *s, uint32_t kind, ThufurTextureView range,
                       uint32_t format)
{
    return texture_view(s, kind, range, format, YES);
}

MetalSurface *render_surface(MetalSurface *s, uint32_t face, uint32_t level,
                             uint32_t format, uint32_t layers)
{
    layers = MAX(1u, layers);
    format = format ?: s.format;
    id<MTLTexture> texture = color_texture(s, format);
    /* A texture made for views, as a placed D3D12 surface is, renders as any
     * color format of its size, which relaxed format casting lets a resource
     * list. */
    BOOL cast = texture && (texture.usage & MTLTextureUsagePixelFormatView) &&
                thufur_render_unit(s.format) == thufur_render_unit(format);
    if (!texture || (!thufur_render_unit(s.format) && s.format != 44) ||
        !thufur_render_unit(format) ||
        !(thufur_surface_view_compatible(s.format, format) || cast) ||
        level >= s.texture.mipmapLevelCount ||
        (uint64_t)face + layers >
            (s.kind == THUFUR_TEXTURE_3D
                 ? MAX(1u, s.volume >> level)
                 : thufur_texture_layers(s.kind, s.volume))) {
        return nil;
    }
    if (!face && !level && s.kind == THUFUR_TEXTURE_2D && format == s.format) {
        return s;
    }
    uint64_t key = (uint64_t)format << 48 | (uint64_t)layers << 32 |
                   (uint64_t)face << 16 | level;
    if (s.renderView && s.renderKey == key) {
        return s.renderView;
    }
    MetalSurface *view = [MetalSurface new];
    view.texture = [texture
        newTextureViewWithPixelFormat:format == s.format
                                          ? texture.pixelFormat
                                          : native_color_format(format)
                          textureType:
                              s.samples > 1
                                  ? (layers > 1
                                         ? MTLTextureType2DMultisampleArray
                                         : MTLTextureType2DMultisample)
                              : s.kind == THUFUR_TEXTURE_3D ? MTLTextureType3D
                              : layers > 1 ? MTLTextureType2DArray
                                           : MTLTextureType2D
                               levels:NSMakeRange(level, 1)
                               slices:NSMakeRange(s.kind == THUFUR_TEXTURE_3D
                                                      ? 0
                                                      : face,
                                                  s.kind == THUFUR_TEXTURE_3D
                                                      ? 1
                                                      : layers)];
    view.width = MAX(1u, texture.width >> level);
    view.height = MAX(1u, texture.height >> level);
    view.volume = layers;
    view.kind = s.kind == THUFUR_TEXTURE_3D ? THUFUR_TEXTURE_3D
                : layers > 1                ? THUFUR_TEXTURE_2D_ARRAY
                                            : THUFUR_TEXTURE_2D;
    view.format = format;
    view.samples = s.samples;
    view.depthPlane = s.kind == THUFUR_TEXTURE_3D ? face : 0;
    if (!view.texture) {
        return nil;
    }
    // One retained subresource view keeps encoder identity stable and bounded.
    s.renderKey = key;
    s.renderView = view;
    return view;
}
int prepare_border(MetalContext *r, MetalSurface *s)
{
    if (s.borderMask) {
        touch_derived(r, s.borderCopy, nil);
        return 0;
    }
    /* Identical sampling of a white mask measures the in-image weight. */
    MTLTextureDescriptor *d = texture_descriptor(
        s, MTLPixelFormatR8Unorm, sample_texture(s).mipmapLevelCount);
    uint64_t bytes = thufur_texture_size(s.width, s.height, s.volume, s.kind,
                                         d.mipmapLevelCount, 1);
    int status = reserve_working(r, bytes);
    if (status) {
        return status;
    }
    if (defer_draw(r)) {
        return -4;
    }
    id<MTLTexture> mask = [r->device newTextureWithDescriptor:d];
    NSMutableData *pixels =
        working_data(r, (size_t)s.width * s.height *
                            (s.kind == THUFUR_TEXTURE_2D_ARRAY ? 1 : s.volume));
    if (!mask || !pixels) {
        return -3;
    }
    memset(pixels.mutableBytes, 255, pixels.length);
    for (unsigned face = 0; face < thufur_texture_layers(s.kind, s.volume);
         face++) {
        uint32_t w = s.width, h = s.height,
                 z = s.kind == THUFUR_TEXTURE_2D_ARRAY ? 1 : s.volume;
        for (unsigned level = 0; level < d.mipmapLevelCount; level++) {
            [mask replaceRegion:MTLRegionMake3D(0, 0, 0, w, h, z)
                    mipmapLevel:level
                          slice:face
                      withBytes:pixels.bytes
                    bytesPerRow:w
                  bytesPerImage:w * h];
            w = MAX(1u, w / 2);
            h = MAX(1u, h / 2);
            z = MAX(1u, z / 2);
        }
    }
    s.borderMask = cube_sampling_view(mask);
    if (!s.borderMask) {
        return -3;
    }
    bytes = mask.allocatedSize;
    status = reserve_working(r, bytes);
    if (status) {
        s.borderMask = nil;
        return status;
    }
    s.borderCopy = add_derived(r, s, 2, s.borderMask, bytes);
    return 0;
}

static int define_levels(void *opaque, uint32_t sid, uint32_t width,
                         uint32_t height, uint32_t volume, uint32_t kind,
                         uint32_t format, uint32_t levels,
                         uint32_t atomic_views)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        if (r && sid < IMAGE_IDS && thufur_depth_unit(format)) {
            return depth_storage_define(r, sid, width, height, volume, kind,
                                        format, levels);
        }
        BOOL video = format == 44;
        if (!r || sid >= IMAGE_IDS || !width || !height ||
            width > THUFUR_TEXTURE_DIMENSION ||
            height > THUFUR_TEXTURE_DIMENSION ||
            (!video && !thufur_texel_unit(format) &&
             (format < 1 || format > 2)) ||
            (video && (width % 2 || height % 2 || levels != 1 ||
                       (kind != THUFUR_TEXTURE_2D &&
                        kind != THUFUR_TEXTURE_2D_ARRAY))) ||
            !levels || levels > THUFUR_ALPHA_MIP_LEVELS) {
            return -1;
        }
        uint32_t rawUnit = video ? 1 : thufur_texel_unit(format);
        BOOL mixed =
            !video && rawUnit && thufur_texel_storage_unit(format) != rawUnit;
        uint32_t unit = mixed ? 16 : rawUnit ? rawUnit : 4;
        uint64_t bytes = thufur_texture_size(width, height, volume, kind,
                                             levels, mixed ? rawUnit : unit);
        if (!bytes) {
            return -1;
        }
        if (video) {
            bytes += bytes / 2;
        }
        uint64_t rawBytes = mixed ? bytes : 0;
        if (mixed) {
            bytes += rawBytes / rawUnit * 16;
        }
        @synchronized(context_lock(r)) {
            if (r->failed) {
                return -4;
            }
            int reserved =
                reserve_image(r, sid, surface_at(r, sid).bytes, bytes);
            if (reserved) {
                return reserved;
            }
            MetalPending *last = r->pending.lastObject;
            MetalSurface *s = [MetalSurface new];
            s.width = width;
            s.height = height;
            s.volume = volume;
            s.kind = kind;
            s.bytes = bytes;
            s.format = format;
            if (mixed) {
                s.packedPixels = [NSMutableData dataWithLength:rawBytes];
                if (!s.packedPixels) {
                    return -3;
                }
            }
            ThufurMipTransferTile first = thufur_mip_transfer_tile(
                width, height, kind == THUFUR_TEXTURE_3D ? volume : 1, unit, 1,
                0);
            if (!first.tiles || (r->resident[@(sid)] && r->imageLease)) {
                return -1;
            }
            size_t tileBytes = (size_t)first.region[3] * first.region[4] *
                               first.region[5] * unit;
            NSMutableData *pixels = r->resident[@(sid)]
                                        ? r->imagePixels
                                        : working_data(r, tileBytes);
            if (!pixels || tileBytes > pixels.length) {
                return -3;
            }
            /* Include initialization storage before creating the texture,
             * then replace this estimate with its actual allocated size. */
            reserved = reserve_image(r, sid, surface_at(r, sid).bytes, bytes);
            if (reserved) {
                return reserved;
            }
            BOOL raw32 = format == 34 || atomic_views;
            s.atomicViews = raw32;
            MTLPixelFormat pixelFormat = video   ? MTLPixelFormatR8Unorm
                                         : raw32 ? MTLPixelFormatR32Uint
                                                 : native_color_format(format);
            MTLTextureDescriptor *d =
                texture_descriptor(s, pixelFormat, levels);
            if (video || thufur_render_unit(format)) {
                /* Target-independent rasterization writes it from a shader. */
                d.usage |=
                    MTLTextureUsageRenderTarget | MTLTextureUsageShaderWrite;
            }
            id<MTLTexture> storage = [r->device newTextureWithDescriptor:d];
            if (!storage) {
                return -3;
            }
            s.texture = raw32 ? typed_view(s, storage, levels) : storage;
            if (!s.texture) {
                return -3;
            }
            if (video) {
                d.width /= 2;
                d.height /= 2;
                d.pixelFormat = MTLPixelFormatRG8Unorm;
                s.chromaTexture = [r->device newTextureWithDescriptor:d];
                if (!s.chromaTexture) {
                    return -3;
                }
            }
            bytes = rawBytes + storage.allocatedSize +
                    s.chromaTexture.allocatedSize;
            reserved = reserve_image(r, sid, surface_at(r, sid).bytes, bytes);
            if (reserved) {
                return reserved;
            }
            s.bytes = bytes;
            /* Constant initialization needs only one bounded tile. Registered
             * caches reuse the workspace even when the pool is full. */
            uint8_t zero[16] = {0}, native[16] = {0};
            if (format == 1 && !s.atomicViews) {
                thufur_pixels_opaque(native, unit);
            } else if (format == 4) {
                thufur_pixels_native16(native, unit, format, 1);
            } else if (mixed) {
                thufur_texel_expand(zero, 1, format, native);
            }
            uint8_t *data = pixels.mutableBytes;
            memcpy(data, native, unit);
            for (size_t filled = unit; filled < tileBytes;) {
                size_t span = MIN(filled, tileBytes - filled);
                memcpy(data + filled, data, span);
                filled += span;
            }
            for (unsigned plane = 0; plane < (video ? 2u : 1u); plane++) {
                id<MTLTexture> texture = plane ? s.chromaTexture : s.texture;
                uint32_t planeUnit = plane ? 2 : unit;
                for (uint32_t face = 0;
                     face < thufur_texture_layers(kind, volume); face++) {
                    for (uint32_t level = 0; level < levels; level++) {
                        for (uint32_t tile = 0;; tile++) {
                            ThufurMipTransferTile plan =
                                thufur_mip_transfer_tile(
                                    MAX(1u, texture.width >> level),
                                    MAX(1u, texture.height >> level),
                                    kind == THUFUR_TEXTURE_3D
                                        ? MAX(1u, volume >> level)
                                        : 1,
                                    planeUnit, 1, tile);
                            if (!plan.tiles) {
                                return -1;
                            }
                            const uint32_t *box = plan.region;
                            [texture replaceRegion:MTLRegionMake3D(
                                                       box[0], box[1], box[2],
                                                       box[3], box[4], box[5])
                                       mipmapLevel:level
                                             slice:face
                                         withBytes:data
                                       bytesPerRow:box[3] * planeUnit
                                     bytesPerImage:(size_t)box[3] * box[4] *
                                                   planeUnit];
                            if (tile + 1 == plan.tiles) {
                                break;
                            }
                        }
                    }
                }
            }
            discard_derived(r, surface_at(r, sid));
            retire_resource(r, surface_at(r, sid).bytes, last);
            resident_storage(r, sid, surface_at(r, sid).bytes, bytes);
            r->bytes = r->bytes - surface_at(r, sid).bytes + bytes;
            if (surface_at(r, sid)) {
                dx_invalidate_tables(r);
            }
            r->surfaces[sid] = s;
            return 0;
        }
    }
}

/* A definition's textures on the segment's memory, which keeps their bytes.
 * Formats whose texels the host rewrites stay copies. */
int surface_settle(void *opaque, void *segment, uint32_t sid, uint64_t offset,
                   uint64_t room, uint32_t width, uint32_t height,
                   uint32_t volume, uint32_t kind, uint32_t format,
                   uint32_t levels, uint32_t samples, uint32_t atomic_views)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        MetalSegment *owner = (__bridge MetalSegment *)segment;
        BOOL multisampled = samples > 1;
        uint32_t depth =
            multisampled ? format : thufur_depth_storage_format(format);
        BOOL depthy = thufur_depth_unit(format) != 0;
        uint32_t rawUnit = thufur_texel_unit(format);
        /* Definitions were validated, but Metal asserts on what slips by. */
        uint32_t largest =
            MAX(MAX(width, height), kind == THUFUR_TEXTURE_3D ? volume : 1);
        if (!largest || !height || !width || !volume || !levels ||
            levels > 32u - (uint32_t)__builtin_clz(largest)) {
            return -1;
        }
        if (!r || !owner || sid >= IMAGE_IDS || depth == 7 || format == 44 ||
            format == 121 ||
            (!depthy && !thufur_compressed_unit(format) && rawUnit &&
             thufur_texel_storage_unit(format) != rawUnit) ||
            (atomic_views && !thufur_uav_cast_storage(format))) {
            return -1;
        }
        @synchronized(context_lock(r)) {
            if (r->failed) {
                return -4;
            }
            MetalSurface *s = [MetalSurface new];
            s.width = width;
            s.height = height;
            s.volume = volume;
            s.kind = kind;
            s.format = depthy && !multisampled ? depth : format;
            s.samples = samples;
            BOOL stencil = depthy && (depth == 9 || depth == 10 ||
                                      depth == 61 || depth == 80);
            BOOL raw32 = !depthy && (format == 34 || atomic_views);
            s.atomicViews = raw32;
            MTLTextureDescriptor *d;
            if (multisampled) {
                d = [MTLTextureDescriptor new];
                d.textureType = volume > 1 ? MTLTextureType2DMultisampleArray
                                           : MTLTextureType2DMultisample;
                d.arrayLength = volume;
                d.width = width;
                d.height = height;
                d.sampleCount = samples;
                d.usage = MTLTextureUsageRenderTarget |
                          MTLTextureUsageShaderRead |
                          MTLTextureUsagePixelFormatView;
            } else if (depthy) {
                d = [MTLTextureDescriptor new];
                d.textureType = kind == THUFUR_TEXTURE_2D
                                    ? MTLTextureType2D
                                    : MTLTextureType2DArray;
                d.arrayLength = thufur_texture_layers(kind, volume);
                d.width = width;
                d.height = height;
                d.mipmapLevelCount = levels;
                d.usage =
                    MTLTextureUsageRenderTarget | MTLTextureUsageShaderRead;
            } else {
                d = texture_descriptor(s, MTLPixelFormatInvalid, levels);
                if (thufur_render_unit(format)) {
                    d.usage |= MTLTextureUsageRenderTarget |
                               MTLTextureUsageShaderWrite;
                }
            }
            d.pixelFormat = depthy  ? (depth == 8 ? MTLPixelFormatDepth16Unorm
                                                  : MTLPixelFormatDepth32Float)
                            : raw32 ? MTLPixelFormatR32Uint
                                    : native_color_format(format);
            if (d.pixelFormat == MTLPixelFormatInvalid) {
                return -1;
            }
            allow_atomics(d);
            d.storageMode = MTLStorageModeShared;
            d.hazardTrackingMode = MTLHazardTrackingModeTracked;
            NSMutableArray<id<MTLTexture>> *textures = [NSMutableArray array];
            uint64_t at = offset, end = offset + room;
            for (unsigned plane = 0; plane < (stencil ? 2u : 1u); plane++) {
                if (plane) {
                    d.pixelFormat = MTLPixelFormatStencil8;
                }
                MTLSizeAndAlign size =
                    [r->device heapTextureSizeAndAlignWithDescriptor:d];
                at = (at + size.align - 1) & ~(uint64_t)(size.align - 1);
                if (!size.size || at + size.size > end) {
                    return -1;
                }
                id<MTLTexture> texture =
                    [owner.heap newTextureWithDescriptor:d offset:at];
                if (!texture) {
                    return -3;
                }
                [textures addObject:texture];
                at += size.size;
            }
            id<MTLTexture> storage = textures[0];
            if (depthy) {
                s.depthTexture = storage;
                s.stencilTexture = stencil ? textures[1] : nil;
            } else if (raw32) {
                s.texture = typed_view(s, storage, levels);
            } else {
                s.texture = storage;
            }
            if (!depthy && !s.texture) {
                return -3;
            }
            flush_render(r);
            retire_pending(r, NO);
            discard_derived(r, surface_at(r, sid));
            dx_invalidate_tables(r);
            r->surfaces[sid] = s;
            return 0;
        }
    }
}

static int define_format(void *r, uint32_t sid, uint32_t w, uint32_t h,
                         uint32_t f)
{
    return define_levels(r, sid, w, h, 1, 2, f, 1, 0);
}
static int mip_define(void *r, uint32_t sid, uint32_t w, uint32_t h, uint32_t d,
                      uint32_t kind, uint32_t f, uint32_t levels,
                      uint32_t atomic_views)
{
    if (atomic_views > 1 || (atomic_views && !thufur_uav_cast_storage(f))) {
        return -1;
    }
    if (thufur_compressed_unit(f)) {
        return compressed_define(r, sid, w, h, d, kind, f, levels);
    }
    return f == 1 || f == 2 || f == 44 || thufur_texel_unit(f) ||
                   thufur_depth_unit(f)
               ? define_levels(r, sid, w, h, d, kind, f, levels, atomic_views)
               : -1;
}

int color_define(void *r, uint32_t sid, uint32_t w, uint32_t h, uint32_t f)
{
    return f <= 2 || f == 7 || f == 8 || f == 10
               ? define_format(r, sid, w, h, f)
               : -1;
}
int depth_define(void *r, uint32_t sid, uint32_t w, uint32_t h)
{
    return define_format(r, sid, w, h, 9);
}
void surface_destroy(void *opaque, uint32_t sid)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        if (!r || sid >= IMAGE_IDS) {
            return;
        }
        @synchronized(context_lock(r)) {
            flush_render(r);
            retire_pending(r, NO);
            discard_derived(r, surface_at(r, sid));
            retire_resource(r, surface_at(r, sid).bytes, r->pending.lastObject);
            resident_storage(r, sid, surface_at(r, sid).bytes, 0);
            r->bytes -= surface_at(r, sid).bytes;
            if (surface_at(r, sid)) {
                dx_invalidate_tables(r);
            }
            r->surfaces[sid] = nil;
        }
    }
}
uint64_t allocated(void *opaque)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        @synchronized(context_lock(r)) {
            return resource_bytes(r) + resident_bytes(r, NO);
        }
    }
}
EXPORT const ThufurSVGA3DMipStorage *thufur_svga3d_mip_storage(void)
{
    static const ThufurSVGA3DMipStorage api = {
        sizeof(api),        mip_define, mip_upload,
        mip_upload_regions, mip_clear,  compressed_supported};
    return &api;
}

/* Unbound programmable samplers retain their declared texture type. */
MetalSurface *unbound_texture(MetalContext *r, uint32_t kind, uint32_t type)
{
    if (kind == THUFUR_TEXTURE_CUBE_ARRAY) {
        return unbound_texture(r, 5, type);
    }
    BOOL multisampled =
        kind == THUFUR_TEXTURE_2D_MS || kind == THUFUR_TEXTURE_2D_MS_ARRAY;
    BOOL atomic = type == METAL_UNBOUND_ATOMIC;
    if ((!multisampled && (kind < 2 || kind > 5)) ||
        type > METAL_UNBOUND_ATOMIC ||
        (atomic && (multisampled || kind == THUFUR_TEXTURE_CUBE)) ||
        (multisampled && ![r->device supportsTextureSampleCount:4])) {
        return nil;
    }
    unsigned slot = type * 6 + (multisampled ? kind - THUFUR_TEXTURE_2D_MS + 4
                                             : kind - THUFUR_TEXTURE_2D);
    MetalSurface *s = r->unboundTextures[slot];
    if (s) {
        return s;
    }
    uint32_t unit = type && !atomic ? 16 : 4;
    uint64_t bytes = (multisampled                  ? 4
                      : kind == THUFUR_TEXTURE_CUBE ? 6
                                                    : 1) *
                     unit;
    if (reserve_resource(r, 0, bytes)) {
        return nil;
    }
    MTLTextureDescriptor *desc = [MTLTextureDescriptor
        texture2DDescriptorWithPixelFormat:atomic ? MTLPixelFormatR32Uint
                                           : type == 1
                                               ? MTLPixelFormatRGBA32Uint
                                           : type == 2
                                               ? MTLPixelFormatRGBA32Sint
                                               : MTLPixelFormatRGBA8Unorm
                                     width:1
                                    height:1
                                 mipmapped:NO];
    desc.textureType = multisampled ? (kind == THUFUR_TEXTURE_2D_MS
                                           ? MTLTextureType2DMultisample
                                           : MTLTextureType2DMultisampleArray)
                       : kind == THUFUR_TEXTURE_CUBE     ? MTLTextureTypeCube
                       : kind == THUFUR_TEXTURE_3D       ? MTLTextureType3D
                       : kind == THUFUR_TEXTURE_2D_ARRAY ? MTLTextureType2DArray
                                                         : MTLTextureType2D;
    desc.storageMode =
        multisampled ? MTLStorageModePrivate : MTLStorageModeShared;
    desc.sampleCount = multisampled ? 4 : 1;
    desc.usage =
        MTLTextureUsageShaderRead | (multisampled ? MTLTextureUsageRenderTarget
                                                  : MTLTextureUsageShaderWrite);
    if (atomic) {
        desc.usage |= MTLTextureUsageShaderAtomic;
    }
    id<MTLTexture> image = [r->device newTextureWithDescriptor:desc];
    if (!image) {
        return nil;
    }
    bytes = image.allocatedSize;
    if (reserve_resource(r, 0, bytes)) {
        return nil;
    }
    const uint32_t pixel[4] = {type ? 0 : 0xff000000, 0, 0, 0};
    if (multisampled) {
        MTLRenderPassDescriptor *pass =
            [MTLRenderPassDescriptor renderPassDescriptor];
        pass.colorAttachments[0].texture = image;
        pass.colorAttachments[0].loadAction = MTLLoadActionClear;
        pass.colorAttachments[0].storeAction = MTLStoreActionStore;
        id<MTLCommandBuffer> command = ordered_command(r);
        id<MTLRenderCommandEncoder> encoder =
            [command renderCommandEncoderWithDescriptor:pass];
        if (!encoder) {
            return nil;
        }
        [encoder endEncoding];
        if (submit_batched(r, command)) {
            return nil;
        }
    } else {
        for (unsigned face = 0; face < (kind == THUFUR_TEXTURE_CUBE ? 6u : 1u);
             face++) {
            [image replaceRegion:MTLRegionMake3D(0, 0, 0, 1, 1, 1)
                     mipmapLevel:0
                           slice:face
                       withBytes:pixel
                     bytesPerRow:unit
                   bytesPerImage:unit];
        }
    }
    s = [MetalSurface new];
    s.width = s.height = s.volume = 1;
    s.kind = multisampled
                 ? (kind == THUFUR_TEXTURE_2D_MS ? THUFUR_TEXTURE_2D
                                                 : THUFUR_TEXTURE_2D_ARRAY)
                 : kind;
    s.samples = multisampled ? 4 : 0;
    s.format = atomic ? 77 : type ? 46 + type : 2;
    s.bytes = bytes;
    s.texture = image;
    r->bytes += bytes;
    r->unboundTextures[slot] = s;
    return s;
}
