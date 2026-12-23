#include "draw-internal.h"
#include "dx-bindings.h"
#include "thufur/guest.h"
#include "thufur/sm5.h"

@implementation MetalDXTable
@end
@implementation MetalDXBindings
@end

void dx_forget_bindings(MetalContext *r)
{
    for (unsigned i = 0; i < DX_SHARED_BUCKETS; i++) {
        r->dxShared[i] = nil;
    }
    r->dxSharedCount = 0;
}

static uint64_t bindings_hash(MetalShader *shader,
                              const ThufurDXResourceView *views, uint32_t count)
{
    uint64_t hash = (uintptr_t)(__bridge void *)shader;
    const uint32_t *words = (const uint32_t *)views;
    for (size_t i = 0; i < count * sizeof(*views) / sizeof(*words); i++) {
        hash = (hash ^ words[i]) * 0x9e3779b97f4a7c15ull;
        hash ^= hash >> 29;
    }
    return hash;
}

/* Guest state names the same few resource sets frame after frame. Equal inputs
 * share one immutable record, so its table survives between draws. */
static MetalDXBindings *shared_bindings(MetalContext *r, MetalShader *shader,
                                        const ThufurDXResourceView *views,
                                        uint32_t count,
                                        const ThufurSM5Sampler *samplers);

MetalDXBindings *dx_shader_bindings(MetalContext *r, MetalShader *shader,
                                    const ThufurDXResourceView *views,
                                    uint32_t count,
                                    const ThufurSM5Sampler *samplers)
{
    if (!r || !views || !samplers) {
        return nil;
    }
    os_unfair_lock_lock(&r->dxSharedLock);
    MetalDXBindings *bindings =
        shared_bindings(r, shader, views, count, samplers);
    os_unfair_lock_unlock(&r->dxSharedLock);
    return bindings;
}

static MetalDXBindings *shared_bindings(MetalContext *r, MetalShader *shader,
                                        const ThufurDXResourceView *views,
                                        uint32_t count,
                                        const ThufurSM5Sampler *samplers)
{
    if (!shader || count != shader->dxResourceCount ||
        count > THUFUR_DX_RESOURCE_BINDINGS) {
        return NULL;
    }
    uint64_t hash = bindings_hash(shader, views, count);
    MetalDXBindings *__strong *bucket = &r->dxShared[hash % DX_SHARED_BUCKETS];
    for (MetalDXBindings *entry = *bucket; entry; entry = entry->next) {
        if (entry->hash == hash && entry.shader == shader &&
            !memcmp(entry->views, views, count * sizeof(*views)) &&
            !memcmp(entry->samplers, samplers, sizeof(entry->samplers))) {
            return entry;
        }
    }
    uint32_t used = 0;
    for (unsigned i = 0; i < count; i++) {
        used |= shader->dxResources[i] >> 16;
        if (views[i].flags & ~7u) {
            return NULL;
        }
    }
    for (unsigned i = 0; i < THUFUR_DX_SAMPLERS; i++) {
        if ((used & (1u << i)) && !thufur_sm5_sampler_valid(&samplers[i])) {
            return NULL;
        }
    }
    if (r->dxSharedCount >= DX_SHARED_LIMIT) {
        dx_forget_bindings(r);
    }
    r->dxSharedCount++;
    MetalDXBindings *bindings = [MetalDXBindings new];
    bindings.shader = shader;
    memcpy(bindings->views, views, count * sizeof(*views));
    memcpy(bindings->samplers, samplers, sizeof(bindings->samplers));
    bindings->hash = hash;
    bindings->next = *bucket;
    *bucket = bindings;
    os_unfair_lock_lock(&r->dxBindingsLock);
    if (!r->dxBindings) {
        r->dxBindings = [NSHashTable weakObjectsHashTable];
    }
    [r->dxBindings addObject:bindings];
    os_unfair_lock_unlock(&r->dxBindingsLock);
    return bindings;
}

void *dx_bindings(void *opaque, uint32_t stage, uint32_t slot,
                  const ThufurDXResourceView *views, uint32_t count,
                  const ThufurSamplerState *samplers)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        if (!r || stage > 2 || slot >= SHADER_SLOTS) {
            return NULL;
        }
        MetalShader *shader = r->shaders[stage][slot];
        if (!shader || !samplers) {
            return NULL;
        }
        uint32_t used = 0;
        for (unsigned i = 0; i < shader->dxResourceCount; i++) {
            used |= shader->dxResources[i] >> 16;
        }
        for (unsigned i = 0; i < THUFUR_DX_SAMPLERS; i++) {
            if ((used & (1u << i)) && !thufur_sampler_valid(&samplers[i])) {
                return NULL;
            }
        }
        ThufurSM5Sampler values[THUFUR_DX_SAMPLERS] = {0};
        for (unsigned i = 0; i < THUFUR_DX_SAMPLERS; i++) {
            ThufurSamplerState state = thufur_sampler_effective(samplers[i]);
            values[i] = (ThufurSM5Sampler){.u = state.u,
                                           .v = state.v,
                                           .w = state.w,
                                           .mip = state.mip,
                                           .min = state.min,
                                           .mag = state.mag,
                                           .lod_bias = state.lod_bias,
                                           .min_lod = state.min_lod,
                                           .max_lod = state.max_lod,
                                           .anisotropy = state.anisotropy,
                                           .compare = state.compare};
            for (unsigned lane = 0; lane < 4; lane++) {
                values[i].border[lane] =
                    ((state.border >> (lane == 3 ? 24 : 16 - lane * 8)) & 255) /
                    255.f;
            }
        }
        /* The records have their own lock: joining the draw queue here
         * would hold the device lock while queued draws encode. */
        return (__bridge_retained void *)dx_shader_bindings(r, shader, views,
                                                            count, values);
    }
}

int sm5_image_bindings(void *opaque, uint32_t stage, uint32_t slot,
                       const ThufurDXResourceView *views, uint32_t count,
                       const ThufurSM5Sampler *samplers, void **out)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        if (!r || stage >= 3 || slot >= SHADER_SLOTS || !out) {
            return -1;
        }
        MetalDXBindings *bindings = dx_shader_bindings(
            r, r->shaders[stage][slot], views, count, samplers);
        if (!bindings) {
            return -1;
        }
        *out = (__bridge_retained void *)bindings;
        return 0;
    }
}

void dx_release_bindings(void *opaque)
{
    CFBridgingRelease(opaque);
}

void dx_invalidate_tables(MetalContext *r)
{
    [r->dxTables removeAllObjects];
    os_unfair_lock_lock(&r->dxBindingsLock);
    for (MetalDXBindings *bindings in r->dxBindings) {
        bindings.table = nil;
    }
    os_unfair_lock_unlock(&r->dxBindingsLock);
}

static BOOL aliases(const ThufurDXResourceView *view, uint32_t surface,
                    uint32_t face, uint32_t level, uint32_t layers, BOOL volume)
{
    return view->texture != UINT32_MAX && view->texture == surface &&
           thufur_texture_view_overlaps(view->range, face, level, layers,
                                        volume);
}

static BOOL feedback(MetalDXBindings *bindings, uint32_t surface, uint32_t face,
                     uint32_t level, uint32_t layers, BOOL stencil)
{
    for (unsigned i = 0; i < bindings.shader->dxResourceCount; i++) {
        const ThufurDXResourceView *view = &bindings->views[i];
        if ((view->format == 63 || view->format == 82) == stencil &&
            aliases(view, surface, face, level, layers,
                    (bindings.shader->indexedShapes && i < 128
                         ? view->dimension == 4
                         : (bindings.shader->dxResources[i] &
                            THUFUR_DX_RESOURCE_KIND) == 4))) {
            return YES;
        }
    }
    return NO;
}

static int prepare(MetalDraw *s, MetalDXBindings *bindings, MetalDXTable **out)
{
    MetalContext *r = s->r;
    if (feedback(bindings, s->primary.surface, s->primary.face,
                 s->primary.level, s->layers, NO)) {
        return -1;
    }
    for (unsigned j = 0; s->mrt && j < THUFUR_COLOR_TARGETS; j++) {
        if (feedback(bindings, s->colors[j].surface, s->colors[j].face,
                     s->colors[j].level, s->colors[j].layers, NO)) {
            return -1;
        }
    }
    uint32_t attachment = s->draw->depth_attachment;
    uint32_t face = s->raster->depth_face, level = s->raster->depth_level,
             layers = s->raster->depth_layers;
    if ((s->depth->depth_enable && s->depth->depth_write &&
         feedback(bindings, attachment, face, level, layers, NO)) ||
        ((s->depth->stencil_enable || s->depth->two_sided) &&
         s->depth->write_mask &&
         feedback(bindings, attachment, face, level, layers, YES))) {
        return -1;
    }
    return dx_prepare_table(r, bindings, out);
}

static BOOL image_shape(MetalSurface *image, unsigned kind,
                        ThufurTextureView range)
{
    BOOL ms =
        kind == THUFUR_TEXTURE_2D_MS || kind == THUFUR_TEXTURE_2D_MS_ARRAY;
    if (ms != (image.samples > 1) ||
        ((kind == THUFUR_TEXTURE_3D) != (image.kind == THUFUR_TEXTURE_3D))) {
        return NO;
    }
    if (!range.levels) {
        unsigned imageKind =
            kind == THUFUR_TEXTURE_CUBE_ARRAY ? THUFUR_TEXTURE_2D_ARRAY
            : ms ? (kind == THUFUR_TEXTURE_2D_MS ? THUFUR_TEXTURE_2D
                                                 : THUFUR_TEXTURE_2D_ARRAY)
                 : kind;
        return imageKind == image.kind;
    }
    if (kind == THUFUR_TEXTURE_2D || kind == THUFUR_TEXTURE_2D_MS) {
        return range.layers == 1;
    }
    if (kind == THUFUR_TEXTURE_CUBE || kind == THUFUR_TEXTURE_CUBE_ARRAY) {
        return image.width == image.height && !(range.first_layer % 6) &&
               (kind == THUFUR_TEXTURE_CUBE ? range.layers == 6
                                            : !(range.layers % 6)) &&
               (image.kind == THUFUR_TEXTURE_CUBE ||
                image.kind == THUFUR_TEXTURE_2D_ARRAY);
    }
    return YES;
}

/* A table holds resource identities, not contents: it stays valid while each
 * surface still samples the storage it was built from. sRGB copies follow
 * their source's contents, so those refresh on every use. */
static int table_current(MetalContext *r, MetalDXBindings *bindings)
{
    MetalShader *shader = bindings.shader;
    if (!bindings.table || shader->indexedShapes) {
        return 1;
    }
    for (unsigned i = 0; i < shader->dxResourceCount; i++) {
        const ThufurDXResourceView *view = &bindings->views[i];
        if (view->texture == UINT32_MAX) {
            continue;
        }
        MetalSurface *image = surface_at(r, view->texture);
        BOOL stencil = view->format == 63 || view->format == 82;
        if (!image ||
            (image.depthPrepared && !image.sampledDepth && !stencil) ||
            (__bridge void *)sample_texture(image) != bindings->sources[i]) {
            return 1;
        }
        if ((view->flags & 1) && !bindings->invalid[i]) {
            int result = prepare_srgb(r, image);
            if (result) {
                return -3;
            }
        }
    }
    return 0;
}

int dx_prepare_table(MetalContext *r, MetalDXBindings *bindings,
                     MetalDXTable **out)
{
    MetalShader *shader = bindings.shader;
    int current = table_current(r, bindings);
    if (current < 0) {
        return current;
    }
    if (!current) {
        MetalDXTable *table = bindings.table;
        for (MetalDerived *entry in table.pins) {
            touch_derived(r, entry, nil);
        }
        if (track_working(r, table.buffer, table.buffer.allocatedSize)) {
            return -3;
        }
        table.accesses = bindings.accesses;
        *out = table;
        return 0;
    }
    bindings.table = nil;
    NSMutableArray<MetalSurface *> *images = [NSMutableArray array];
    NSMutableOrderedSet<MetalDerived *> *pins =
        [NSMutableOrderedSet orderedSet];
    uint32_t samplerMask = 0;
    bool *invalid = bindings->invalid;
    memset(invalid, 0, sizeof(bindings->invalid));
    for (unsigned i = 0; i < shader->dxResourceCount; i++) {
        const ThufurDXResourceView *view = &bindings->views[i];
        uint32_t declaration = shader->dxResources[i];
        unsigned kind = declaration & THUFUR_DX_RESOURCE_KIND,
                 type = (declaration >> 8) & 3;
        bool indexed = shader->indexedShapes && i < 128;
        bool atomic = declaration & THUFUR_DX_RESOURCE_ATOMIC;
        samplerMask |= declaration >> 16;
        MetalSurface *image = surface_at(r, view->texture);
        if (view->texture != UINT32_MAX && !image) {
            return -1;
        }
        if (indexed && image) {
            kind = image.samples > 1 ? (image.kind == THUFUR_TEXTURE_2D_ARRAY
                                            ? THUFUR_TEXTURE_2D_MS_ARRAY
                                            : THUFUR_TEXTURE_2D_MS)
                                     : image.kind;
            type = thufur_texel_type(view->format ?: image.format);
        }
        if (!indexed && image &&
            (!image_shape(image, kind, view->range) ||
             (view->dimension && ((view->dimension == 2) !=
                                  !!(declaration & THUFUR_DX_RESOURCE_1D))) ||
             thufur_texel_type(view->format ?: image.format) != type)) {
            if (declaration & THUFUR_DX_RESOURCE_WRITE) {
                fprintf(
                    stderr,
                    "thufur_metal image_binding_reject index=%u phase=shape texture=%u format=%u kind=%u declaration=%u\n",
                    i, view->texture, view->format ?: image.format, image.kind,
                    declaration);
                return -1;
            }
            invalid[i] = true;
        }
        BOOL stencil = view->format == 63 || view->format == 82;
        if (!indexed && (declaration & THUFUR_DX_RESOURCE_GATHER) &&
            view->texture != UINT32_MAX && !invalid[i]) {
            uint32_t format = view->format ?: image.format;
            bool sm5 =
                shader->interface.major >= 5 &&
                (thufur_color_unit(format) || thufur_texel_type(format) ||
                 thufur_compressed_unit(format));
            if (!sm5 && !thufur_surface_gather_format(format) &&
                (!image.depthPrepared || stencil)) {
                return -1;
            }
        }
        touch_derived(r, image.depthCopy, nil);
        if (image.depthPrepared && !image.sampledDepth && !stencil) {
            int result =
                prepare_depth(r, view->texture, image.depthSamplingMode);
            if (result) {
                return result;
            }
        }
        bindings->sources[i] = (__bridge void *)sample_texture(image);
        if (invalid[i]) {
            uint32_t shape = image.kind == THUFUR_TEXTURE_3D ? THUFUR_TEXTURE_3D
                             : view->range.layers == 1
                                 ? THUFUR_TEXTURE_2D
                                 : THUFUR_TEXTURE_2D_ARRAY;
            if (image.samples > 1) {
                shape = shape == THUFUR_TEXTURE_2D ? THUFUR_TEXTURE_2D_MS
                                                   : THUFUR_TEXTURE_2D_MS_ARRAY;
            }
            if (!sampling_view(image, shape, view->range, view->format)) {
                return -1;
            }
            /* D3D leaves mismatched SRV reads undefined; validate the
             * descriptor, then read it as an unbound slot. */
            image = nil;
        }
        if (!image) {
            image =
                unbound_texture(r, kind, atomic ? METAL_UNBOUND_ATOMIC : type);
        }
        if ((view->flags & 1) && prepare_srgb(r, image)) {
            return -3;
        }
        bool filterable =
            !indexed || (view->texture != UINT32_MAX && image.samples <= 1 &&
                         type == 0 && view->dimension != 1);
        uint32_t used = filterable ? declaration >> 16 : 0;
        while (used) {
            unsigned sampler = __builtin_ctz(used);
            used &= used - 1;
            const ThufurSM5Sampler *state = &bindings->samplers[sampler];
            bool colored = state->border[0] != 0 || state->border[1] != 0 ||
                           state->border[2] != 0 || state->border[3] != 0;
            if (!state->compare && colored &&
                (state->u == 4 || state->v == 4 || state->w == 4) &&
                prepare_border(r, image)) {
                return -3;
            }
        }
        MetalDerived *copies[] = {image.depthCopy, image.srgbCopy,
                                  image.borderCopy};
        for (unsigned copy = 0; copy < 3; copy++) {
            if (copies[copy]) {
                touch_derived(r, copies[copy], nil);
                [pins addObject:copies[copy]];
            }
        }
        ThufurTextureView range = view->range;
        if (invalid[i]) {
            range = (ThufurTextureView){0};
        }
        if (kind == THUFUR_TEXTURE_3D &&
            (declaration & THUFUR_DX_RESOURCE_WRITE)) {
            range.first_layer = 0;
            range.layers = 1;
        }
        image = declaration & THUFUR_DX_RESOURCE_WRITE
                    ? uav_view(image, kind, range, view->format)
                    : sampling_view(image, kind, range,
                                    invalid[i] ? 0 : view->format);
        if (!image ||
            ((kind == THUFUR_TEXTURE_2D_MS ||
              kind == THUFUR_TEXTURE_2D_MS_ARRAY) != (image.samples > 1)) ||
            (thufur_texel_type(image.format) != type &&
             !(atomic && view->texture == UINT32_MAX))) {
            fprintf(
                stderr,
                "thufur_metal image_binding_reject index=%u phase=view texture=%u format=%u declaration=%u\n",
                i, view->texture, view->format, declaration);
            return -1;
        }
        if (atomic) {
            // Views may omit ShaderAtomic from their reported usage.
            id<MTLTexture> storage = sample_texture(image);
            while (storage.parentTexture) {
                storage = storage.parentTexture;
            }
            if (storage.pixelFormat != MTLPixelFormatR32Uint &&
                storage.pixelFormat != MTLPixelFormatR32Sint) {
                fprintf(
                    stderr,
                    "thufur_metal image_binding_reject index=%u phase=atomic texture=%u format=%u\n",
                    i, view->texture, view->format);
                return -1;
            }
            if (image.format != 77) {
                ThufurTextureView whole = {
                    0, 1, 0,
                    kind == THUFUR_TEXTURE_2D_ARRAY ? image.volume : 1};
                image = sampling_view(image, kind, whole, 77);
                if (!image) {
                    return -1;
                }
            }
        }
        [images addObject:image];
        touch_derived(r, image.depthCopy, nil);
        touch_derived(r, image.srgbCopy, nil);
        touch_derived(r, image.borderCopy, nil);
    }
    {
        unsigned handles = 1, border_count = 0;
        for (unsigned i = 0; i < shader->dxResourceCount; i++) {
            handles += 1 + ((shader->dxResources[i] >> 16) != 0) +
                       !!(shader->dxResources[i] & THUFUR_DX_RESOURCE_COMPARED);
            border_count += __builtin_popcount(shader->dxResources[i] >> 16);
        }
        handles += dx_indexed_handles(shader);
        handles += __builtin_popcount(samplerMask);
        size_t paramsOffset = (handles * sizeof(uint64_t) + 15) & ~(size_t)15;
        size_t bytes = paramsOffset +
                       shader->dxResourceCount * sizeof(DXResourceParams) +
                       THUFUR_DX_SAMPLERS * sizeof(DXSamplerParams) +
                       MAX(1u, border_count) * 16;
        NSMutableData *encoded = working_data(r, bytes);
        if (!encoded) {
            return -3;
        }
        uint64_t *address = encoded.mutableBytes;
        MTLResourceID *ids = (void *)(address + 1);
        DXResourceParams *resources =
            (void *)((uint8_t *)encoded.mutableBytes + paramsOffset);
        DXSamplerParams *samplers =
            (void *)(resources + shader->dxResourceCount);
        float (*borders)[4] = (void *)(samplers + THUFUR_DX_SAMPLERS);
        unsigned border_index = 0;
        NSMutableOrderedSet<id<MTLResource>> *resident =
            [NSMutableOrderedSet orderedSet];
        NSMutableOrderedSet<id<MTLResource>> *writes =
            [NSMutableOrderedSet orderedSet];
        NSMutableArray<id<MTLSamplerState>> *states = [NSMutableArray array];
        NSMutableData *accesses = [NSMutableData data];
        unsigned next = 0;
        for (unsigned i = 0; i < shader->dxResourceCount; i++) {
            MetalSurface *image = images[i];
            const ThufurDXResourceView *view = &bindings->views[i];
            id<MTLTexture> texture =
                (view->flags & 1) ? image.srgbTexture : sample_texture(image);
            if (!texture) {
                return -1;
            }
            ids[next++] = texture.gpuResourceID;
            if (view->texture != UINT32_MAX) {
                id<MTLTexture> storage = surface_at(r, view->texture).texture;
                while (storage.parentTexture) {
                    storage = storage.parentTexture;
                }
                BOOL volume = shader->indexedShapes && i < 128
                                  ? view->dimension == 4
                                  : (shader->dxResources[i] &
                                     THUFUR_DX_RESOURCE_KIND) == 4;
                MetalShaderAccess access = {
                    .resource = storage,
                    .first = view->range.first_level,
                    .count = view->range.levels,
                    .layer = volume ? 0 : view->range.first_layer,
                    .layers = volume ? 1 : view->range.layers,
                    .write =
                        !!(shader->dxResources[i] & THUFUR_DX_RESOURCE_WRITE)};
                [accesses appendBytes:&access length:sizeof(access)];
            }
            if (shader->dxResources[i] & THUFUR_DX_RESOURCE_WRITE) {
                if (!(texture.usage & MTLTextureUsageShaderWrite) ||
                    (view->texture != UINT32_MAX &&
                     !thufur_typed_uav_format(image.format))) {
                    return -1;
                }
                [writes addObject:texture];
            } else {
                [resident addObject:texture];
            }
            if (shader->dxResources[i] >> 16) {
                id<MTLTexture> coverage =
                    image.borderMask ?: sample_texture(image);
                ids[next++] = coverage.gpuResourceID;
                [resident addObject:coverage];
            }
            /* A depth format answers a comparison in hardware; anything else
             * keeps the slot filled and the shader's own comparison. */
            BOOL compared = NO;
            if (shader->dxResources[i] & THUFUR_DX_RESOURCE_COMPARED) {
                MTLPixelFormat format = texture.pixelFormat;
                compared = view->texture != UINT32_MAX && !invalid[i] &&
                           texture.textureType == MTLTextureType2D &&
                           (format == MTLPixelFormatDepth16Unorm ||
                            format == MTLPixelFormatDepth32Float ||
                            format == MTLPixelFormatDepth32Float_Stencil8);
                ids[next++] = texture.gpuResourceID;
            }
            resources[i].flags =
                (view->texture != UINT32_MAX && !invalid[i]) |
                (!(thufur_texel_channels(image.format) & 8) ? 2 : 0) |
                (image.format == 29 ? 4 : 0) | ((view->flags & 4) ? 8 : 0) |
                (image.samples > 1 ? 16 : 0) | (compared ? 32 : 0);
            bool volumeUav =
                (shader->dxResources[i] & THUFUR_DX_RESOURCE_WRITE) &&
                (shader->dxResources[i] & THUFUR_DX_RESOURCE_KIND) == 4;
            resources[i].elements =
                volumeUav ? view->range.layers
                : shader->indexedShapes && i < 128 && image.samples > 1
                    ? image.samples
                    : view->elements;
            resources[i].reserved = volumeUav ? view->range.first_layer : 0;
            uint32_t used = shader->dxResources[i] >> 16;
            while (used) {
                unsigned sampler = __builtin_ctz(used);
                used &= used - 1;
                if (shader->indexedShapes && i < 128 &&
                    (view->texture == UINT32_MAX || image.samples > 1 ||
                     thufur_texel_type(image.format) != 0 ||
                     view->dimension == 1)) {
                    memset(borders[border_index++], 0, 16);
                } else if (!thufur_sampler_border(
                               image.format, bindings->samplers[sampler].border,
                               borders[border_index++])) {
                    return -1;
                }
            }
            resources[i].shadow = thufur_comparison_precision(image.format)
                                      << 25 |
                                  ((view->flags & 2) ? 1u << 24 : 0);
        }
        if (shader->indexedShapes) {
            int result = dx_encode_indexed(r, bindings, images, ids + next,
                                           resources, resident);
            if (result) {
                return result;
            }
            next += dx_indexed_handles(shader);
        }
        for (unsigned i = 0; i < THUFUR_DX_SAMPLERS; i++) {
            if (!(samplerMask & (1u << i))) {
                continue;
            }
            ThufurSM5Sampler state = bindings->samplers[i];
            /* A comparison reads only the border's depth, and Metal's
             * borders hold zero or one. */
            BOOL bordered = state.u == 4 || state.v == 4;
            BOOL white = bordered && state.border[0] == 1.0f;
            id<MTLSamplerState> sampler = sampler_state(
                r, state.min, state.mag, state.u, state.v, state.w, state.mip,
                state.anisotropy, 0, state.min_lod, state.max_lod,
                state.reduction, state.compare | (white ? 16 : 0));
            if (!sampler) {
                return -3;
            }
            ids[next++] = sampler.gpuResourceID;
            [states addObject:sampler];
            samplers[i].state[1] = state.mag;
            samplers[i].state[2] = state.u;
            samplers[i].state[3] = state.v;
            samplers[i].bias = state.lod_bias;
            samplers[i].addressW = state.w;
            // Offset sampling also needs min/mip filters before address
            // folding.
            samplers[i].shadow = state.min | state.anisotropy << 8 |
                                 state.mip << 17 | state.compare << 20;
            samplers[i].minLod = state.min_lod;
            samplers[i].maxLod = state.max_lod;
            samplers[i].anisotropy = state.anisotropy;
            /* Metal has no sampler bias or mirror-once comparison here, and
             * its anisotropic comparison is its own. */
            samplers[i].hardware =
                state.compare && state.u != 5 && state.v != 5 &&
                (!bordered || white || state.border[0] == 0.0f) &&
                state.lod_bias == 0 && state.anisotropy <= 1 &&
                !state.reduction;
        }
        /* The GPU self-pointer is not part of a binding's identity. Keep the
         * shader alive with the cached value so its key cannot alias a later
         * object at the same address. */
        address[0] = (uintptr_t)(__bridge void *)shader;
        NSData *key = [encoded copy];
        MetalDXTable *table = [r->dxTables objectForKey:key];
        if (table) {
            r->tableHits++;
        } else {
            id<MTLBuffer> buffer =
                working_buffer(r, bytes, MTLResourceStorageModeShared);
            if (!buffer) {
                return -3;
            }
            r->tableMisses++;
            address[0] = buffer.gpuAddress + paramsOffset;
            memcpy(buffer.contents, encoded.bytes, bytes);
            table = [MetalDXTable new];
            table.shader = shader;
            table.buffer = buffer;
            table.resources = resident.array;
            table.writes = writes.array;
            table.states = states;
            table.pins = pins.array;
            [r->dxTables setObject:table forKey:key];
        }
        bindings.table = table;
        bindings.accesses = accesses;
        bindings.table.accesses = accesses;
    }
    if (track_working(r, bindings.table.buffer,
                      bindings.table.buffer.allocatedSize)) {
        return -3;
    }
    *out = bindings.table;
    return 0;
}

static MetalDXBindings *unit_bindings(MetalDraw *s, MetalShader *shader,
                                      unsigned stage)
{
    unsigned limit = stage ? THUFUR_PIXEL_SAMPLERS : THUFUR_VERTEX_SAMPLERS;
    unsigned first = stage ? 0 : THUFUR_VERTEX_SAMPLER;
    ThufurDXResourceView views[THUFUR_DX_RESOURCE_BINDINGS] = {0};
    ThufurSamplerState samplers[THUFUR_DX_SAMPLERS] = {0};
    for (unsigned i = 0; i < shader->dxResourceCount; i++) {
        unsigned resource = shader->dxResourceIndices[i];
        if (resource >= limit) {
            return nil;
        }
        unsigned unit = first + resource;
        const ThufurSamplerState *state = &s->plan.samplers[unit];
        MetalSurface *image = surface_at(s->r, s->bindings[unit]);
        views[i] = (ThufurDXResourceView){
            .texture = s->bindings[unit],
            .format = state->view_format,
            .elements = state->buffer_elements,
            .range = state->view,
            .flags = thufur_sampler_srgb(state) |
                     (thufur_comparison_precision(image.format) > 1 ? 2 : 0)};
        uint32_t used = shader->dxResources[i] >> 16;
        for (unsigned sampler = 0; sampler < THUFUR_DX_SAMPLERS; sampler++) {
            if (!(used & (1u << sampler))) {
                continue;
            }
            if (sampler >= limit) {
                return nil;
            }
            samplers[sampler] = s->plan.samplers[first + sampler];
        }
    }
    MetalDXBindings *previous = s->r->unitBindings[stage];
    if (previous.shader == shader &&
        !memcmp(previous->views, views,
                shader->dxResourceCount * sizeof(*views)) &&
        !memcmp(previous->samplers, samplers, sizeof(samplers))) {
        return previous;
    }
    uint32_t slot = stage ? s->draw->pixel_shader : s->draw->vertex_shader;
    void *created = dx_bindings((__bridge void *)s->r, stage, slot, views,
                                shader->dxResourceCount, samplers);
    s->r->unitBindings[stage] = CFBridgingRelease(created);
    return s->r->unitBindings[stage];
}

int dx_prepare_bindings(MetalDraw *s)
{
    MetalShader *shaders[] = {s->vs, s->ps, s->gs, s->hull, s->domain};
    if (s->expansion && s->expansion->root) {
        MetalDXTable *root = space_root_table(s->r, s->expansion->root);
        if (!root) {
            return -3;
        }
        for (unsigned stage = 0; stage < 5; stage++) {
            if (shaders[stage] && shaders[stage]->rootBound) {
                s->dxTables[stage] = root;
                s->memoryTables[stage] = root;
            }
        }
    }
    for (unsigned stage = 0; stage < 5; stage++) {
        if (!shaders[stage] || !shaders[stage]->dxResourceCount) {
            continue;
        }
        MetalDXBindings *bindings =
            stage >= 3 ? ((__bridge MetalTessellationBindings *)
                              s->expansion->tessellation[stage - 3])
                             .images
            : s->expansion
                ? (__bridge MetalDXBindings *)s->expansion->bindings[stage]
                : unit_bindings(s, shaders[stage], stage);
        if (!bindings || bindings.shader != shaders[stage]) {
            return -1;
        }
        MetalDXTable *table = nil;
        int result = prepare(s, bindings, &table);
        if (result) {
            return result;
        }
        s->dxTables[stage] = table;
    }
    return 0;
}

/* Argument buffers name resources indirectly. Every stage that runs as a
 * compute kernel must declare its UAVs as well as its read-only views. */
void dx_compute_table(id<MTLComputeCommandEncoder> encoder, MetalDXTable *table,
                      NSUInteger index)
{
    if (!table) {
        return;
    }
    [encoder setBuffer:table.buffer offset:table.bufferOffset atIndex:index];
    for (unsigned write = 0; write < 2; write++) {
        NSArray<id<MTLResource>> *resources =
            write ? table.writes : table.resources;
        if (resources.count) {
            id<MTLResource> __unsafe_unretained values[resources.count];
            [resources getObjects:values range:NSMakeRange(0, resources.count)];
            [encoder useResources:values
                            count:resources.count
                            usage:MTLResourceUsageRead |
                                  (write ? MTLResourceUsageWrite : 0)];
        }
    }
}

static void use_resources(id<MTLRenderCommandEncoder> encoder,
                          NSArray<id<MTLResource>> *resources,
                          MTLResourceUsage usage)
{
    if (resources.count) {
        id<MTLResource> __unsafe_unretained values[resources.count];
        [resources getObjects:values range:NSMakeRange(0, resources.count)];
        [encoder useResources:values
                        count:resources.count
                        usage:usage
                       stages:MTLRenderStageVertex | MTLRenderStageFragment];
    }
}

void dx_use_bindings(id<MTLRenderCommandEncoder> encoder,
                     NSArray<id<MTLResource>> *resources)
{
    use_resources(encoder, resources, MTLResourceUsageRead);
}

void dx_use_writes(id<MTLRenderCommandEncoder> encoder,
                   NSArray<id<MTLResource>> *resources)
{
    use_resources(encoder, resources,
                  MTLResourceUsageRead | MTLResourceUsageWrite);
}
