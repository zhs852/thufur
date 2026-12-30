#include "completion-internal.h"
#include "thufur/svga3d/segment.h"
#include "thufur/pixels.h"
#include "thufur/svga3d/copy.h"

@implementation MetalSegment
@end

static uint64_t segment_limit(void *opaque)
{
    MetalContext *r = (__bridge MetalContext *)opaque;
    return r->device.hasUnifiedMemory ? r->device.maxBufferLength : 0;
}

static void *segment_create(void *opaque, uint64_t bytes, void **cpu)
{
    MetalContext *r = (__bridge MetalContext *)opaque;
    if (!cpu || !bytes || bytes & 65535 || bytes > segment_limit(opaque)) {
        return NULL;
    }
    @autoreleasepool {
        MTLHeapDescriptor *descriptor = [MTLHeapDescriptor new];
        descriptor.type = MTLHeapTypePlacement;
        descriptor.storageMode = MTLStorageModeShared;
        descriptor.size = bytes;
        /* D3D11 has no barriers, and placed textures are its render targets. */
        descriptor.hazardTrackingMode = MTLHazardTrackingModeTracked;
        if (@available(macOS 26.4, *)) {
            if (r->device.supportsPlacementSparse) {
                descriptor.maxCompatiblePlacementSparsePageSize =
                    MTLSparsePageSize64;
            }
        }
        MetalSegment *segment = [MetalSegment new];
        segment.heap = [r->device newHeapWithDescriptor:descriptor];
        segment.buffer = [segment.heap
            newBufferWithLength:bytes
                        options:MTLResourceStorageModeShared |
                                MTLResourceHazardTrackingModeTracked
                         offset:0];
        if (!segment.buffer.contents ||
            (uintptr_t)segment.buffer.contents & 16383) {
            return NULL;
        }
        *cpu = segment.buffer.contents;
        @synchronized(context_lock(r)) {
            r->segmentBytes += bytes;
        }
        return (__bridge_retained void *)segment;
    }
}

static void segment_destroy(void *opaque, void *handle)
{
    MetalContext *r = (__bridge MetalContext *)opaque;
    @synchronized(context_lock(r)) {
        drain(r);
        MetalSegment *segment = (__bridge_transfer MetalSegment *)handle;
        r->segmentBytes -= MIN(r->segmentBytes, segment.buffer.length);
    }
}

/* No-copy storage over the allocation's bytes. Untracked where the GPU never
 * writes the buffer and the guest writes only bytes no encoded reader still
 * uses; tracked where the GPU writes it, so its own readers wait for the
 * writes. A buffer made from the heap would share the heap's tracking. */
static int segment_buffer(void *opaque, void *handle, uint64_t offset,
                          uint32_t bytes, uint32_t tracked, void **buffer,
                          void **data)
{
    MetalContext *r = (__bridge MetalContext *)opaque;
    MetalSegment *segment = (__bridge MetalSegment *)handle;
    if (!r || !segment || !buffer || !data || !bytes || offset % vm_page_size ||
        offset > segment.buffer.length ||
        bytes > segment.buffer.length - offset) {
        return -1;
    }
    @autoreleasepool {
        MetalStreamBuffer *placed = [MetalStreamBuffer new];
        uint8_t *cpu = (uint8_t *)segment.buffer.contents + offset;
        placed.storage = [r->device
            newBufferWithBytesNoCopy:cpu
                              length:bytes
                             options:
                                 MTLResourceStorageModeShared |
                                 (tracked
                                      ? MTLResourceHazardTrackingModeTracked
                                      : MTLResourceHazardTrackingModeUntracked)
                                 deallocator:nil];
        placed.filled =
            [r->device newBufferWithLength:8
                                   options:MTLResourceStorageModeShared];
        if (!placed.storage || !placed.filled) {
            return -3;
        }
        memset(placed.filled.contents, 0, 8);
        placed.segment = segment;
        *data = cpu;
        *buffer = (__bridge_retained void *)placed;
        return 0;
    }
}

/* The copy is a blit on the render queue, so it follows the draws that
 * made the image and precedes whatever is encoded after it. Metal sizes the
 * destination by whole rows. A scaled store first renders its part of the
 * image into a texture the segment keeps, which queue order and hazard
 * tracking make safe to reuse. */
static int segment_store(void *opaque, void *handle, uint32_t sid,
                         const ThufurBlitRect *from, const ThufurBlitRect *to,
                         const ThufurBlitRect *part, uint64_t offset,
                         uint32_t pitch)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        MetalSegment *segment = (__bridge MetalSegment *)handle;
        if (!r || !segment || !from || !to || !part || sid >= IMAGE_IDS) {
            return -1;
        }
        @synchronized(context_lock(r)) {
            if (r->failed) {
                return -4;
            }
            MetalSurface *s = render_surface(surface_at(r, sid), 0, 0, 0, 0);
            uint64_t rows = (uint64_t)pitch * part->height;
            if (!s.texture || s.samples > 1 ||
                s.texture.textureType != MTLTextureType2D ||
                thufur_texel_type(s.format) ||
                thufur_mip_native_unit(s.format) != 4 ||
                !thufur_blit_rect_valid(*from, s.width, s.height) ||
                !part->width || !part->height || part->x < to->x ||
                part->y < to->y ||
                (uint64_t)part->x + part->width > (uint64_t)to->x + to->width ||
                (uint64_t)part->y + part->height >
                    (uint64_t)to->y + to->height ||
                (offset | pitch) & 3 || pitch / 4 < part->width ||
                offset > segment.buffer.length ||
                rows > segment.buffer.length - offset) {
                return -1;
            }
            id<MTLTexture> image = s.texture;
            MTLOrigin origin = MTLOriginMake(from->x + part->x - to->x,
                                             from->y + part->y - to->y, 0);
            id<MTLCommandBuffer> command = operation_command(r);
            if (from->width != to->width || from->height != to->height) {
                image = segment.scaled;
                if (image.pixelFormat != s.texture.pixelFormat ||
                    image.width < part->width || image.height < part->height) {
                    int reserved = reserve_transient(r, (uint64_t)part->width *
                                                            part->height * 4);
                    if (reserved) {
                        return reserved;
                    }
                    MTLTextureDescriptor *d = [MTLTextureDescriptor
                        texture2DDescriptorWithPixelFormat:s.texture.pixelFormat
                                                     width:part->width
                                                    height:part->height
                                                 mipmapped:NO];
                    d.storageMode = MTLStorageModePrivate;
                    d.usage = MTLTextureUsageRenderTarget;
                    image = segment.scaled =
                        [r->device newTextureWithDescriptor:d];
                }
                int tracked = track_working(r, image, image.allocatedSize);
                if (tracked) {
                    return tracked;
                }
                id<MTLRenderPipelineState> pipeline =
                    blit_pipeline(r, image.pixelFormat);
                if (!pipeline) {
                    return -4;
                }
                MTLRenderPassDescriptor *pass =
                    [MTLRenderPassDescriptor renderPassDescriptor];
                pass.colorAttachments[0].texture = image;
                pass.colorAttachments[0].loadAction = MTLLoadActionDontCare;
                pass.colorAttachments[0].storeAction = MTLStoreActionStore;
                id<MTLRenderCommandEncoder> encoder =
                    [command renderCommandEncoderWithDescriptor:pass];
                if (!encoder) {
                    return -4;
                }
                [encoder setRenderPipelineState:pipeline];
                [encoder setViewport:(MTLViewport){0, 0, part->width,
                                                   part->height, 0, 1}];
                [encoder setScissorRect:(MTLScissorRect){0, 0, part->width,
                                                         part->height}];
                /* The whole image's rectangle, seen from the part. */
                float values[12] = {from->x,
                                    from->y,
                                    from->width,
                                    from->height,
                                    (float)to->x - part->x,
                                    (float)to->y - part->y,
                                    to->width,
                                    to->height,
                                    1,
                                    1};
                [encoder setFragmentBytes:values
                                   length:sizeof(values)
                                  atIndex:0];
                [encoder setFragmentTexture:s.texture atIndex:0];
                [encoder drawPrimitives:MTLPrimitiveTypeTriangle
                            vertexStart:0
                            vertexCount:3];
                [encoder endEncoding];
                origin = MTLOriginMake(0, 0, 0);
            }
            id<MTLBlitCommandEncoder> copy = [command blitCommandEncoder];
            if (!copy) {
                return -4;
            }
            [copy copyFromTexture:image
                             sourceSlice:0
                             sourceLevel:0
                            sourceOrigin:origin
                              sourceSize:MTLSizeMake(part->width, part->height,
                                                     1)
                                toBuffer:segment.buffer
                       destinationOffset:offset
                  destinationBytesPerRow:pitch
                destinationBytesPerImage:rows];
            [copy endEncoding];
            return submit_batched(r, command);
        }
    }
}

static int segment_load(void *opaque, void *handle, uint32_t offset,
                        uint32_t pitch, uint32_t slice, uint32_t sid,
                        uint32_t face, uint32_t level, const uint32_t *image)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        MetalStreamBuffer *rows = (__bridge MetalStreamBuffer *)handle;
        if (!r || !rows || !image || sid >= IMAGE_IDS) {
            return -1;
        }
        @synchronized(context_lock(r)) {
            if (r->failed) {
                return -4;
            }
            MetalSurface *s = surface_at(r, sid);
            id<MTLTexture> texture = s.texture;
            uint64_t bytes = (uint64_t)slice * image[5];
            if (!texture || s.samples > 1 || s.depthTexture ||
                level >= texture.mipmapLevelCount || !pitch || !bytes ||
                offset > rows.storage.length ||
                bytes > rows.storage.length - offset) {
                return -1;
            }
            if (surface_rewritten(s)) {
                return 1;
            }
            id<MTLCommandBuffer> command = operation_command(r);
            id<MTLBlitCommandEncoder> copy = [command blitCommandEncoder];
            if (!copy) {
                return -4;
            }
            [copy copyFromBuffer:rows.storage
                       sourceOffset:rows.storageOffset + offset
                  sourceBytesPerRow:pitch
                sourceBytesPerImage:slice
                         sourceSize:MTLSizeMake(image[3], image[4], image[5])
                          toTexture:texture
                   destinationSlice:face
                   destinationLevel:level
                  destinationOrigin:MTLOriginMake(image[0], image[1],
                                                  image[2])];
            [copy endEncoding];
            return submit_batched(r, command);
        }
    }
}

static int segment_copy(void *opaque, void *node, void *handle, uint64_t source,
                        uint64_t destination, uint64_t bytes)
{
    @autoreleasepool {
        MetalSegment *segment = (__bridge MetalSegment *)handle;
        return copy_segment(opaque, node, segment.buffer, source, destination,
                            bytes);
    }
}

static int segment_fill(void *opaque, void *node, void *handle, uint64_t offset,
                        uint64_t bytes, uint32_t pattern)
{
    @autoreleasepool {
        MetalSegment *segment = (__bridge MetalSegment *)handle;
        return fill_segment(opaque, node, segment.buffer, offset, bytes,
                            pattern);
    }
}

EXPORT const ThufurSVGA3DCopy *thufur_svga3d_copy(void)
{
    static const ThufurSVGA3DCopy api = {
        sizeof(api),      segment_copy,    segment_fill,   copy_poll,
        copy_read_buffer, copy_read_begin, copy_read_poll, copy_filled};
    return &api;
}

EXPORT const ThufurSVGA3DSegment *thufur_svga3d_segment(void)
{
    static const ThufurSVGA3DSegment api = {
        sizeof(api),    segment_limit, segment_create, segment_destroy,
        segment_buffer, segment_store, segment_load};
    return &api;
}
