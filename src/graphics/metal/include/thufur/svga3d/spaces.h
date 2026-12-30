#ifndef THUFUR_SVGA3D_SPACES_H
#define THUFUR_SVGA3D_SPACES_H
#include <stdint.h>
#include "thufur/svga3d/sm5.h"

/* What a D3D12 stage binds in place of its tables, which shaders read through
 * the guest's descriptors. The same bytes back both binding structures. */
typedef struct ThufurRootBlock {
    uint64_t self_, windows, views, view_params, samplers, sampler_params;
    uint64_t locks; /* 4096 words that serialize 64-bit atomics. */
    uint64_t heaps[2];
    uint32_t window_bits, window_count;
    uint32_t view_count; /* The view table's entries, which bound its index. */
    uint32_t reserved;
    uint32_t words[68]; /* The root signature's, then the view words. */
} ThufurRootBlock;
_Static_assert(sizeof(ThufurRootBlock) == 360, "MSL root layout");

typedef struct ThufurSpaceView {
    uint32_t slot;      /* The placed surface. */
    uint32_t format;    /* SVGA format of the view. */
    uint32_t dimension; /* The shape, a protocol view_class. */
    uint32_t first_mip, mips, first_layer, layers;
    uint32_t plane;   /* 0 color or depth, 1 stencil. */
    uint32_t mapping; /* D3D12's component mapping. */
    /* A volume UAV's first layer and layer count, which it reads through. */
    uint32_t params[4];
} ThufurSpaceView;

/* A tile's mapping: into the segment at `offset`, unmapped, or, for a tile the
 * GPU has not touched, mapped and unmapped to end stale translations. */
enum { THUFUR_TILE_UNMAP, THUFUR_TILE_MAP, THUFUR_TILE_SPARE };
typedef struct ThufurTileOp {
    uint32_t level, slice, x, y, mode, reserved;
    uint64_t offset;
} ThufurTileOp;

typedef struct ThufurSVGA3DSpaces {
    uint32_t size;
    /* The bits of a window; zero without placement sparse buffers. */
    uint32_t (*window_bits)(void *);
    /* The D3D12 resource binding tier the host's samplers allow. */
    uint32_t (*binding_tier)(void *);
    /* THUFUR_EXT_D3D12_* features the host implements. */
    uint64_t (*features)(void *);
    /* THUFUR_EXT_FORMAT_* features a D3D12 resource of an SVGA3D format has.
     */
    uint64_t (*format_features)(void *, uint32_t format);
    void *(*create)(void *, void *segment);
    void (*destroy)(void *, void *space);
    /* Maps whole 64 KiB tiles, in a run of the segment, or unmaps them. */
    int (*map)(void *, void *space, uint64_t va, uint64_t offset,
               uint64_t bytes);
    int (*unmap)(void *, void *space, uint64_t va, uint64_t bytes,
                 uint64_t spare);
    /* The window holding `va`, as a buffer a draw can bind. */
    void *(*window)(void *, void *space, uint64_t va);
    /* A stream-output target at `va`, counting at `filled` in guest memory.
     * The space owns it. */
    void *(*stream_target)(void *, void *space, uint64_t va, uint64_t filled);
    /* A null view clears the entry before its surface is released. */
    int (*view)(void *, void *space, uint32_t index, const ThufurSpaceView *);
    int (*sampler)(void *, void *space, uint32_t index,
                   const ThufurSM5Sampler *);
    void (*root)(void *, void *space, ThufurRootBlock *);
    int (*place)(void *, void *segment, uint32_t slot, uint64_t offset,
                 uint32_t format, uint32_t width, uint32_t height,
                 uint32_t depth, uint32_t kind, uint32_t mips,
                 uint32_t samples);
    /* A D3D10/11 definition's textures at a segment offset, keeping the bytes
     * there; negative if `room` cannot hold them or the host rewrites them. */
    int (*settle)(void *, void *segment, uint32_t slot, uint64_t offset,
                  uint64_t room, uint32_t width, uint32_t height,
                  uint32_t depth, uint32_t kind, uint32_t format,
                  uint32_t levels, uint32_t samples, uint32_t atomic_views);
    /* The bytes and alignment a placed surface takes; zero if it cannot. */
    uint64_t (*placed_size)(void *, uint32_t format, uint32_t width,
                            uint32_t height, uint32_t depth, uint32_t kind,
                            uint32_t mips, uint32_t samples,
                            uint32_t *alignment);
    void (*forget)(void *, uint32_t slot);
    int (*barrier)(void *);
    int (*fill)(void *, void *space, uint64_t va, uint64_t bytes,
                const void *pattern, uint32_t unit);
    int (*finish)(void *);
    int (*copy_buffer)(void *, void *space, uint64_t to, uint64_t from,
                       uint64_t bytes);
    int (*copy_image)(void *, void *space, uint32_t slot, uint32_t plane,
                      uint32_t face, uint32_t mip, const uint32_t box[6],
                      uint64_t va, uint32_t row, uint32_t image,
                      uint32_t to_image);
    /* A reserved texture's tile shape and packed levels, as dx12::Tiling
     * encodes them; zero if it cannot be reserved. */
    uint64_t (*tiling)(void *, uint32_t format, uint32_t width, uint32_t height,
                       uint32_t depth, uint32_t kind, uint32_t mips,
                       uint32_t samples);
    int (*place_tiled)(void *, void *space, uint32_t slot, uint32_t format,
                       uint32_t width, uint32_t height, uint32_t depth,
                       uint32_t kind, uint32_t mips, uint32_t samples);
    int (*tiles)(void *, void *space, uint32_t slot, const ThufurTileOp *,
                 uint32_t count);
} ThufurSVGA3DSpaces;
#endif
