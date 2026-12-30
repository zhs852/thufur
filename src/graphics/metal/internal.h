#ifndef THUFUR_METAL_PRIVATE_H
#define THUFUR_METAL_PRIVATE_H
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <os/lock.h>
@class MetalContext;
#include "thufur/svga3d/backend.h"
#include "thufur/protocol-registers.h"
#include "thufur/memory.h"
#include "thufur/svga3d/query.h"
#include "thufur/svga3d/mipmaps.h"
#include "thufur/svga3d/async-ops.h"
#include "thufur/svga3d/renderer.h"
#include "thufur/draw.h"
#include "thufur/svga3d/shaders.h"
#include "thufur/svga3d/state.h"
#include "thufur/svga3d/formats.h"
#include "thufur/svga3d/batch.h"
#include "thufur/svga3d/geometry.h"
#include "thufur/svga3d/stream.h"
#include "thufur/svga3d/sm5.h"
#include "thufur/svga3d/blit.h"
#include "thufur/svga3d/targets.h"
#include "thufur/shader.h"
#include "thufur/geometry.h"
#include "thufur/shader-metal.h"
#include <stdio.h>
#include <string.h>
#include <time.h>
#include <os/lock.h>
#include <pthread.h>
#include <stdatomic.h>

/* Addressability ceiling; objects are created only for live resources. */
#define IMAGE_IDS 65536
#define DRAW_TOUCH_SLOTS 16384
#define DRAW_TOUCHES 256
/* A chunk ends a render pass, so it spans a guest packet's draws; the pending
 * bound spans several packets so that the CPU can run ahead of the GPU. */
#define METAL_CHUNK_OPERATIONS 256
#define METAL_EXPANSION_BUFFERS 13
#define METAL_SCRATCH_REVIEW 16384 /* Draws between scratch reviews. */
#define METAL_PENDING_OPERATIONS 4096
#define DX_SHARED_BUCKETS 4096
#define DX_SHARED_LIMIT 8192
#define SHADER_SLOTS THUFUR_SVGA3D_SHADER_SLOTS
#define EXPORT __attribute__((visibility("default")))

void metal_report(int severity, const char *detail, const char *format, ...)
    __attribute__((format(printf, 3, 4)));
/* A command buffer of `queue`, named `label`, whose failure reports Metal's
 * underlying cause and, under THUFUR_METAL_ENCODER_STATUS=1, which costs GPU
 * time, the encoders that faulted. */
id<MTLCommandBuffer> new_command(id<MTLCommandQueue> queue, NSString *label);
extern BOOL metal_encoder_status;

static inline MTLCompileOptions *compile_options(void)
{
    MTLCompileOptions *options = [MTLCompileOptions new];
    options.languageVersion = MTLLanguageVersion3_1;
    if (@available(macOS 15.0, *)) {
        options.mathMode = MTLMathModeSafe;
    } else {
        options.fastMathEnabled = NO;
    }
    return options;
}

static inline id<MTLLibrary> builtin_library(id<MTLDevice> device,
                                             NSString *source, const char *name)
{
    NSError *error = nil;
    id<MTLLibrary> library = [device newLibraryWithSource:source
                                                  options:compile_options()
                                                    error:&error];
    if (!library) {
        metal_report(THUFUR_REPORT_ERROR,
                     error.description.UTF8String ?: "allocation failed",
                     "Compiling the built-in %s library failed", name);
    }
    return library;
}

/* Whether fragment functions read their color targets in raster order, as
 * Apple GPUs' tile memory lets them: programmable blending and forced logic
 * ops run in place there, and through a capture pass elsewhere. */
static inline BOOL programmable_blending(id<MTLDevice> device)
{
    return [device supportsFamily:MTLGPUFamilyApple1] &&
           device.areRasterOrderGroupsSupported;
}

@class MetalSurface, MetalSegment;
@interface MetalStreamBuffer : NSObject
@property(nonatomic, strong) id<MTLBuffer> storage, filled;
/* Where a target starts in its storage and counts in `filled`; a D3D12 target
 * is a run of a window that counts in guest memory. */
@property(nonatomic) NSUInteger storageOffset, filledOffset;
@property(nonatomic, weak) id cache;
@property(nonatomic, strong) MetalSurface *renderView;
@property(nonatomic, strong)
    NSMutableDictionary<NSNumber *, id<MTLTexture>> *typedViews;
/* A placed buffer's segment, which its storage aliases and keeps alive. */
@property(nonatomic, strong) MetalSegment *segment;
@end

@interface MetalResident : NSObject {
  @public
    _Atomic bool displayPinned;
    _Atomic bool copyPinned;
}
@property(nonatomic) uint32_t sid, busy;
@property(nonatomic) uint64_t external, native, lastUse;
@property(nonatomic, weak) MetalStreamBuffer *buffer;
@property(nonatomic, strong) id<MTLCommandBuffer> command;
@end

@class MetalDerived;
@interface MetalSurface : NSObject
/* Holds a reserved texture resident, since no heap does. */
@property(nonatomic, strong) id tiledResidency;
@property(nonatomic) BOOL atomicViews;
@property(nonatomic, strong) id<MTLBuffer> renderStorage;
@property(nonatomic, strong) MetalDerived *bufferCopy;
@property(nonatomic, strong) MetalSurface *renderView;
@property(nonatomic) uint64_t renderKey;
@property(nonatomic, strong) MetalSurface *samplingView;
@property(nonatomic) ThufurTextureView samplingRange;
@property(nonatomic) uint32_t samplingFormat;
@property(nonatomic) uint32_t samplingKind;
@property(nonatomic, strong) id<MTLTexture> texture;
@property(nonatomic, strong) id<MTLTexture> chromaTexture;
@property(nonatomic, strong) id<MTLTexture> sampledCube;
@property(nonatomic, strong) id<MTLTexture> borderMask;
@property(nonatomic, strong) id<MTLTexture> srgbTexture;
@property(nonatomic, strong) id<MTLTexture> depthTexture;
@property(nonatomic, strong) id<MTLTexture> sampledDepth;
@property(nonatomic, strong) id<MTLTexture> stencilTexture;
@property(nonatomic, strong) NSMutableData *depth;
@property(nonatomic, strong) id<MTLBuffer> depthWords;
@property(nonatomic, strong) NSMutableData *packedPixels;
@property(nonatomic) uint32_t width, height, volume, kind, format, samples;
@property(nonatomic) uint32_t depthCompare, depthPlane;
@property(nonatomic) uint64_t bytes;
@property(nonatomic, strong) MetalDerived *depthCopy, *srgbCopy, *borderCopy;
@property(nonatomic) BOOL depthPrepared;
/* Depth views write through to their root; the sampled copy is current while
 * its generation matches. */
@property(nonatomic, weak) MetalSurface *root;
@property(nonatomic) uint64_t depthGeneration, sampledGeneration;
@property(nonatomic) uint32_t depthSamplingMode;
@end

@interface MetalDerived : NSObject
@property(nonatomic, weak) MetalSurface *owner;
@property(nonatomic, strong) id<MTLTexture> texture;
@property(nonatomic, strong) id<MTLCommandBuffer> command;
@property(nonatomic) uint64_t bytes, lastUse;
@property(nonatomic) unsigned kind;
@property(nonatomic) uint64_t pinnedDraw;
@end

@interface MetalAllocationLedger : NSObject {
  @public
    atomic_uint_fast64_t temporary, authoritative;
}
@property(nonatomic, readonly) uint64_t totalBytes, authorityBytes;
@end

@interface MetalAllocation : NSObject
@property(nonatomic, weak, readonly) id storage;
@property(nonatomic, readonly) uint64_t bytes;
@property(nonatomic, readonly) BOOL authoritative;
@property(nonatomic, strong, readonly) MetalAllocationLedger *ledger;
@property(nonatomic) uint64_t workingScope;
@property(nonatomic) uint64_t peak; /* Largest scratch request this review. */
- (instancetype)initWithStorage:(id)storage
                          bytes:(uint64_t)bytes
                  authoritative:(BOOL)authoritative
                         ledger:(MetalAllocationLedger *)ledger;
@end

@class MetalEntry;
@class MetalPipeline;
@interface MetalShader : NSObject {
  @public
    uint32_t slots[THUFUR_ATTRIBUTES], registers[THUFUR_ATTRIBUTES],
        attributeCount, outputBytes;
    uint32_t spillRegisters[2];
    uint32_t pointPosition, pointSize;
    uint32_t positionRegister, distanceRegisters[8];
    uint32_t cullDistances, geometry[4], primitiveOutput, layerOutput,
        viewportOutput;
    uint32_t coordinateOffsets[32][4], colorOffsets[7];
    /* The guest constants packing reads lie below uniformLimit. */
    uint32_t uniformSource[256], uniformCount, uniformLimit;
    float literalValues[1024];
    uint32_t samplerMask, rawSamplers, samplerTypes, declaredTypes,
        samplerReturns;
    uint32_t rootBound;
    uint32_t dxResourceCount, dxResources[THUFUR_DX_RESOURCE_BINDINGS];
    uint32_t dxResourceIndices[THUFUR_DX_RESOURCE_BINDINGS];
    uint32_t computeGroup[3], storageCount;
    ThufurTessellationInfo tessellation;
    ThufurStorageBinding storage[THUFUR_STORAGE_BINDINGS];
    uint32_t booleanMask;
    uint32_t integerMask;
    ThufurShaderInterface interface, inputInterface;
    BOOL depthOutput, colorOutput, conditionalColor;
    BOOL coherentMemory, earlyDepthStencil, discards, fragmentStage;
    /* Whether the source takes a primitive argument: 0 until a draw asks. */
    uint8_t primitiveArgument;
    uint32_t colorMask, linkageSlots, indexedShapes;
    ThufurShaderStructure *structure;
    uint32_t geometryStreams, rasterStream, outputStride;
}
/* The backend's own kernels come as one whole library. */
@property(nonatomic, strong) id<MTLLibrary> library;
@property(nonatomic, strong) NSString *source;
@property(nonatomic, strong) NSData *definition;
/* A guest shader's libraries, one for each entry point a draw has asked for
 * or a prefetch expects, shared by the shaders of one source. */
@property(nonatomic, strong)
    NSMutableDictionary<NSString *, MetalEntry *> *entries;
@property(nonatomic, strong) id<MTLComputePipelineState> transform, cull;
@property(nonatomic, strong) MTLVertexDescriptor *descriptor;
@property(nonatomic, strong)
    NSMutableDictionary<NSString *, id<MTLComputePipelineState>> *computes;
/* The compute pipelines a preparation started and that are still building,
 * by function; `computes` and this are read and written under the shader. */
@property(nonatomic, strong)
    NSMutableDictionary<NSString *, MetalPipeline *> *computeBuilds;
@property(nonatomic, strong) NSData *tokens;
@property(nonatomic, strong)
    NSMutableDictionary<NSNumber *, MetalShader *> *geometryVariants;
@end

typedef struct MetalShaderAccess {
    __unsafe_unretained id<MTLResource> resource;
    uint64_t first, count;
    uint32_t layer, layers;
    BOOL write;
} MetalShaderAccess;

@interface MetalSegment : NSObject
@property(nonatomic, strong) id<MTLHeap> heap;
@property(nonatomic, strong) id<MTLBuffer> buffer;
/* Where a scaled store renders before its rows go into the segment. */
@property(nonatomic, strong) id<MTLTexture> scaled;
@end

@interface MetalDXTable : NSObject
@property(nonatomic, strong) MetalShader *shader;
@property(nonatomic, strong) NSData *accesses;
@property(nonatomic, strong) NSArray<id<MTLResource>> *writes;
@property(nonatomic, strong) id<MTLBuffer> buffer;
@property(nonatomic) NSUInteger bufferOffset;
@property(nonatomic, strong) NSArray<id<MTLResource>> *resources;
@property(nonatomic, strong) NSArray<id<MTLSamplerState>> *states;
@property(nonatomic, strong) NSArray<MetalDerived *> *pins;
@end

void dx_compute_table(id<MTLComputeCommandEncoder>, MetalDXTable *, NSUInteger);

@interface MetalDXBindings : NSObject {
  @public
    ThufurDXResourceView views[THUFUR_DX_RESOURCE_BINDINGS];
    ThufurSM5Sampler samplers[THUFUR_DX_SAMPLERS];
    /* What the table was built from; retained through its resources. */
    const void *sources[THUFUR_DX_RESOURCE_BINDINGS];
    bool invalid[THUFUR_DX_RESOURCE_BINDINGS];
    uint64_t hash;
    MetalDXBindings *next;
}
@property(nonatomic, strong) MetalShader *shader;
@property(nonatomic, strong) MetalDXTable *table;
@property(nonatomic, strong) NSData *accesses;
@end

@interface MetalStorageBindings : NSObject
@property(nonatomic, strong) MetalShader *shader;
@property(nonatomic, strong) NSData *views;
@property(nonatomic, strong) NSArray *buffers;
@end

@interface MetalTessellationBindings : NSObject
@property(nonatomic, strong) MetalShader *shader;
@property(nonatomic, strong) MetalDXBindings *images;
@property(nonatomic, strong) MetalStorageBindings *memory;
@property(nonatomic, strong) NSData *constants, *classes;
@end
@interface MetalIndirectDraw : NSObject
@property(nonatomic, strong) id<MTLBuffer> state, indices;
@property(nonatomic, strong) NSData *parameters;
@property(nonatomic) uint32_t primitives;
@end
id<MTLComputePipelineState> indirect_pipeline(MetalContext *, NSString *);
int sm5_indirect_draw(void *, const ThufurIndirectDrawInput *,
                      ThufurIndirectDrawPlan *);

int sm5_tessellation_bindings(void *, const ThufurTessellationBindings *,
                              void **);
int sm5_storage_bindings(MetalShader *, const ThufurSM5Memory *, uint32_t,
                         MetalStorageBindings **);
int sm5_graphics_plan(void *, uint32_t, uint32_t, ThufurSM5GraphicsPlan *);
int sm5_graphics_bindings(void *, uint32_t, uint32_t, const ThufurSM5Memory *,
                          uint32_t, void **);
void sm5_graphics_release(void *);
int sm5_memory_table(MetalContext *, MetalShader *, const ThufurSM5Memory *,
                     id<MTLBuffer> *, NSUInteger *,
                     NSMapTable<id<MTLResource>, NSNumber *> *);

void *dx_bindings(void *, uint32_t, uint32_t, const ThufurDXResourceView *,
                  uint32_t, const ThufurSamplerState *);
MetalDXBindings *dx_shader_bindings(MetalContext *, MetalShader *,
                                    const ThufurDXResourceView *, uint32_t,
                                    const ThufurSM5Sampler *);
int sm5_image_bindings(void *, uint32_t, uint32_t, const ThufurDXResourceView *,
                       uint32_t, const ThufurSM5Sampler *, void **);
int dx_prepare_table(MetalContext *, MetalDXBindings *, MetalDXTable **);
void dx_forget_bindings(MetalContext *);
void dx_release_bindings(void *);
void dx_invalidate_tables(MetalContext *);

typedef struct MetalPipelineKey {
    uint32_t blend[THUFUR_BLEND_COUNT];
    uintptr_t identity[8];
    uint32_t targetFormats[THUFUR_COLOR_TARGETS];
    uint32_t targetMasks[THUFUR_COLOR_TARGETS];
} MetalPipelineKey;
typedef struct MetalPipelineRecipe {
    uint32_t blend[THUFUR_BLEND_COUNT];
    uint32_t alpha, colorFormat, componentType, depthFormat, stencilFormat;
    uint32_t depth32, retained, blendMode, flat, generatedDepth;
    uint32_t samples, targets, supersample, primitiveWidth, statistics;
    uint32_t masked;
    uint32_t targetFormats[THUFUR_COLOR_TARGETS];
    uint32_t targetMasks[THUFUR_COLOR_TARGETS];
} MetalPipelineRecipe;
typedef struct MetalTargets {
    MetalSurface *__strong views[THUFUR_COLOR_TARGETS];
    uint32_t masks[THUFUR_COLOR_TARGETS], first;
    /* The smallest extent and layer count of the views, which D3D12 lets
     * differ: drawing stays within the smallest. */
    uint32_t width, height, volume;
    BOOL mismatched;
} MetalTargets;
int target_views(MetalContext *, const ThufurColorTarget *, MetalTargets *);
MetalSurface *buffer_target(MetalContext *, const ThufurColorTarget *);
int buffer_targets_transfer(MetalContext *, const ThufurColorTarget *,
                            const MetalTargets *, BOOL upload);
int buffer_clear(void *, void *, uint32_t, uint32_t, const void *, uint32_t,
                 const ThufurClearRect *, uint32_t);
MTLPixelFormat native_color_format(uint32_t format);
uint64_t image_storage_offset(MetalSurface *, unsigned face, unsigned level,
                              unsigned levels, unsigned unit);
MetalSurface *sampling_view(MetalSurface *, uint32_t kind, ThufurTextureView,
                            uint32_t format);
MetalSurface *uav_view(MetalSurface *, uint32_t kind, ThufurTextureView,
                       uint32_t format);
MetalSurface *depth_view(MetalSurface *, uint32_t face, uint32_t level,
                         uint32_t layers);
int depth_storage_define(MetalContext *, uint32_t sid, uint32_t width,
                         uint32_t height, uint32_t volume, uint32_t kind,
                         uint32_t format, uint32_t levels);
int depth_storage_io(MetalContext *, MetalSurface *, uint32_t face,
                     uint32_t level, void *, size_t bytes, bool upload);

/* A render pipeline, built on the pipeline queue from the moment a draw first
 * asks for it: a pass records its draws before it encodes them, so the
 * pipelines it meets for the first time compile side by side instead of one
 * behind another. `state` is nil until `built` is left, and after a failure. */
@interface MetalPipeline : NSObject {
  @public
    dispatch_group_t built;
    /* Until when work that waits off the adapter's thread (a job, a queued
     * draw, a batch's admission, a D3D12 queue) waits for the build before
     * its draws leave it out. */
    dispatch_time_t patience;
    /* A compute pipeline's build, which work that uses it always waits for. */
    BOOL compute;
}
/* A compute build started when its shader was defined, until it starts. */
@property(nonatomic, strong) NSOperation *operation;
@property(nonatomic, strong) id<MTLRenderPipelineState> state;
@property(nonatomic, strong) MetalShader *vertexShader, *pixelShader;
@property(nonatomic, strong) NSData *recipe;
@property(nonatomic) uint64_t lastUse;
@end

@interface MetalPreparedCompute : NSObject
@property(nonatomic, strong) MetalShader *shader;
@property(nonatomic, strong) NSString *name;
@property(nonatomic, strong) id<MTLComputePipelineState> state;
@end

@interface MetalPreparation : NSObject
@property(nonatomic) ThufurPipelineLease lease;
@property(nonatomic, strong)
    NSMutableDictionary<NSData *, MetalPipeline *> *pipelines;
@property(nonatomic, strong)
    NSMutableDictionary<NSArray *, MetalPreparedCompute *> *computes;
@end

@class MetalSubmission;
/* A whole clear of a texture's first level, waiting to be the load action of
 * the pass that draws to it next. */
@interface MetalClear : NSObject {
  @public
    id<MTLTexture> texture;
    MTLClearColor color;
    double depth;
    BOOL depthAspect;
}
@end

@interface MetalPending : NSObject
@property(nonatomic, strong) id<MTLCommandBuffer> command;
/* Clears no pass has taken yet; any other operation encodes them first. */
@property(nonatomic, strong) NSMutableArray<MetalClear *> *clears;
@property(nonatomic, strong) MetalSubmission *submission;
@property(nonatomic, strong) NSMutableArray<id<MTLBuffer>> *staging;
@property(nonatomic, strong) NSMutableArray<MetalStreamBuffer *> *versions;
@property(nonatomic, strong) MTLRenderPassDescriptor *renderPass;
@property(nonatomic, strong) NSMutableArray *fetches, *draws;
@property(nonatomic, strong) NSMutableOrderedSet<id<MTLResource>> *indirect;
@property(nonatomic, strong) NSMutableData *shaderAccesses;
@property(nonatomic) BOOL shaderWrites;
@property(nonatomic) unsigned operations;
@property(nonatomic) uint64_t stagingBytes, retiredBytes;
@end

@interface MetalSubmission : NSObject
@property(nonatomic, strong) id<MTLSharedEvent> event;
@property(nonatomic, strong) id<MTLCommandQueue> queue;
@property(nonatomic) uint64_t serial;
@property(nonatomic) uint32_t engine, pending;
@property(nonatomic) BOOL failed, sealed;
@end

@interface MetalReadback : NSObject {
  @public
    dispatch_group_t done;
    id<MTLBuffer> pixels;
    int result;
    uint64_t waitNs, readNs, bytes;
    BOOL reported;
}
@end

@interface MetalJob : NSObject {
  @public
    dispatch_group_t done;
    int result;
    NSData *definition;
    MetalShader *shader;
    uint32_t slot;
    NSCondition *pressure;
    BOOL pressurePending;
    uint32_t pressureSid;
    int pressureResult;
    void (*notify)(void *);
    void *user;
}
@end

@interface MetalContext : NSObject {
  @public
    id<MTLDevice> device;
    id<MTLCommandQueue> queue;
    id<MTLCommandQueue> copyQueue;
    id<MTLCommandQueue> displayQueue;
    id<MTLBuffer> displayScratch;
    id<MTLComputePipelineState> displayScanout;
    id<MTLComputePipelineState> displayScanoutWindow;
    dispatch_group_t displayPasses;
    id<MTLSharedEvent> displayEvent;
    uint64_t displaySerial;
    NSMutableData *displayPixels;
    id pipelineCache;
    dispatch_queue_t workQueue;
    /* Draws of the open DMA packet encode here, behind its decoding. The
     * frontend joins before any other backend work and when the packet ends,
     * so retirement, fences and paging see the same order as direct encoding.
     * drawTouched pins the surfaces of queued draws against the worker's own
     * eviction, ahead of those draws' place in the queue. */
    dispatch_queue_t drawQueue;
    dispatch_group_t drawGroup;
    /* What draws recorded for a pass is released on another thread, a pass
     * at a time: freeing it cost the worker about a tenth of its time. */
    dispatch_queue_t releaseQueue;
    NSMutableArray *garbage;
    pthread_t drawThread;
    MetalJob *drawJob;
    _Atomic uint64_t drawQueued;
    _Atomic int drawFailure;
    _Atomic uint32_t drawTouched[DRAW_TOUCH_SLOTS];
    uint32_t drawTouches[DRAW_TOUCHES];
    unsigned drawTouchCount;
    uint32_t drawEpoch;
    BOOL drawScope, batchOpen, drawRunning;
    _Atomic bool drawBlocked;
    NSOperationQueue *shaderQueue, *pipelineQueue, *smallPipelineQueue,
        *computeQueue, *definitionQueue;
    /* Definitions a packet's scan translates before it starts, and those
     * whose translation failed; under the context lock. */
    NSMutableSet<NSData *> *definitionsTranslating, *definitionsFailed;
    NSMutableArray<MetalPending *> *pending;
    /* Spare staging buffers by length, each length's newest last. */
    NSMutableDictionary<NSNumber *, NSMutableArray<id<MTLBuffer>> *>
        *stagingPool;
    uint64_t stagingPoolBytes, retiredBytes;
    /* Input-buffer versions whose last reader retired, for the next version
     * of the same length. Its own lock lets a version start while the draw
     * worker holds the context. */
    NSMutableArray<MetalStreamBuffer *> *versionPool;
    uint64_t versionPoolBytes;
    os_unfair_lock versionLock;
    NSMutableArray<MetalDerived *> *derived;
    NSMutableArray<MetalDerived *> *workingPins;
    MetalAllocationLedger *allocationLedger;
    /* Serials mark what the running draw pinned and which allocations count
     * towards its transient bound. Zero means no draw or scope is open. */
    uint64_t workingSerial, workingDraw, workingScope, workingBytes;
    uint64_t scratchReview;
    NSMutableData *imagePixels;
    id<MTLBuffer> imageScratch;
    BOOL imageLease;
    uint64_t derivedBytes, workingClock;
    NSMutableDictionary<NSNumber *, MetalResident *> *resident;
    NSMutableSet<MetalResident *> *residentPins;
    NSThread *residentThread;
    NSObject *residentMonitor;
    int (*residentEvict)(void *, uint32_t);
    void *residentUser;
    uint64_t residentNativeBytes, residentExternalBytes;
    uint64_t cpuAuthorityBytes, cpuOldBytes, cpuNewBytes;
    BOOL cpuReplacing;
    MetalPending *encoding;
    MetalSubmission *submission;
    id<MTLRenderCommandEncoder> renderEncoder;
    id<MTLTexture> renderColors[THUFUR_COLOR_TARGETS], renderDepth,
        renderStencil;
    id<MTLBuffer> renderVisibility;
    MetalDXTable *renderTables[2];
    id<MTLBuffer> queryBuffers[THUFUR_QUERY_CONTEXTS];
    id<MTLBuffer> statisticsBuffers[THUFUR_QUERY_CONTEXTS];
    NSMutableSet<MetalSubmission *> *statisticsOwners[THUFUR_QUERY_CONTEXTS];
    uint32_t statisticsSelected;
    BOOL statisticsPixel;
    /* Whether the draw selecting pipelines needs thufur_masked. */
    BOOL fragmentMasked;
    id<MTLBuffer> timestampMarker;
    NSMutableArray *queryChunks[THUFUR_QUERY_CONTEXTS];
    NSMutableSet<MetalSubmission *> *queryOwners[THUFUR_QUERY_CONTEXTS];
    bool queryFailed[THUFUR_QUERY_CONTEXTS];
    uint32_t querySelected, queryCount[THUFUR_QUERY_CONTEXTS];
    uint64_t querySamples[THUFUR_QUERY_CONTEXTS];
    unsigned pendingOperations;
    unsigned renderDraws;
    BOOL renderMultisampleAA;
    uint32_t renderWidth, renderHeight, renderSamples;
    MetalSurface *surfaces[IMAGE_IDS];
    MetalShader *shaders[3][SHADER_SLOTS], *streamShader, *statisticsShader,
        *indirectShader;
    MetalSurface *unboundTextures[24];
    NSMutableDictionary<NSData *, MetalPipeline *> *pipelines;
    NSMutableDictionary<NSNumber *, MetalPreparation *> *preparations;
    MetalPreparation *preparing, *selectedPreparation;
    /* Pipelines preparations started that may still be building. */
    NSMutableArray<MetalPipeline *> *building;
    NSCache<NSString *, MetalShader *> *shaderCache;
    NSCache<NSData *, MetalShader *> *shaderDefinitions;
    NSCache<NSData *, MetalDXTable *> *dxTables;
    NSHashTable<MetalDXBindings *> *dxBindings;
    os_unfair_lock dxBindingsLock;
    /* The shared binding records, which the frontend and the draw worker
     * both look up. */
    os_unfair_lock dxSharedLock;
    MetalDXBindings *dxShared[DX_SHARED_BUCKETS];
    uint32_t dxSharedCount;
    MetalDXBindings *unitBindings[2];
    MetalReadback *readback;
    NSMutableDictionary *samplers;
    uint64_t pipelineClock, pipelineHits, pipelineMisses, pipelineEvictions;
    /* Draws left out because their pipeline was still building. */
    uint64_t pipelineSkips;
    /* The pipeline the last draw used, which the next one mostly uses too. */
    MetalPipelineKey lastPipelineKey;
    MetalPipeline *lastPipeline;
    uint64_t tableHits, tableMisses;
    id<MTLBuffer> geometryPositions, geometryOutputs, tessellationScratch;
    id<MTLBuffer> tessellationBuffers[4];
    id<MTLBuffer> expansionScratch[METAL_EXPANSION_BUFFERS], streamSpan;
    id<MTLBuffer> tableArena;
    /* VA space mappings and D3D12 barriers, ordered on the GPU: a command
     * buffer begun after a signal waits for it. */
    id mappingQueue;
    id<MTLEvent> orderEvent;
    uint64_t orderValue;
    /* Dispatches begun right after a D3D12 barrier, with nothing else since,
     * share one concurrent encoder, and a barrier between them is a memory
     * barrier inside it; `chainBarriers` says one was, so the work after the
     * run waits for the run. `commits` counts the queue's command buffers, and
     * the barrier marks are where the last barrier left it. */
    id<MTLComputeCommandEncoder> chain;
    uint64_t chainOrder, commits, barrierCommits, barrierOrder;
    BOOL chainBarriers, afterBarrier;
    NSUInteger tableCursor;
    id<MTLLibrary> blitLibrary;
    id<MTLComputePipelineState> depthSampling;
    NSMutableDictionary<NSNumber *, id<MTLRenderPipelineState>> *blitPipelines;
    id<MTLLibrary> clearLibrary;
    id<MTLComputePipelineState> colorFill;
    id<MTLComputePipelineState> bufferCopy, bufferFill, packedTurn;
    id<MTLLibrary> mipLibrary;
    id<MTLComputePipelineState> mipPipelines[2];
    id<MTLLibrary> srgbLibrary;
    id<MTLComputePipelineState> srgbPipelines[3];
    id<MTLLibrary> multisampleLibrary;
    NSMutableDictionary *multisampleReads, *multisampleWrites;
    NSMutableDictionary<NSNumber *, id<MTLRenderPipelineState>>
        *multisampleDepthCopies;
    NSMutableDictionary<NSNumber *, id<MTLRenderPipelineState>>
        *multisamplePlaneCopies;
    NSMutableDictionary<NSNumber *, id<MTLRenderPipelineState>> *clearPipelines;
    id<MTLLibrary> colorLibrary;
    NSMutableDictionary<NSNumber *, id<MTLRenderPipelineState>> *colorPipelines;
    id<MTLDepthStencilState> depthStates[2][8];
    NSMutableDictionary<NSData *, id<MTLDepthStencilState>> *stencilStates;
    uint64_t budget, bytes, stagingBytes, draws, accepted, rejected, commands,
        transformedBytes;
    /* The segment's bytes, which hold the budget's contents from the native
     * driver on: the pool keeps only what the budget leaves beside it. */
    uint64_t segmentBytes;
    uint64_t renderPasses;
    BOOL failed, batch, profile;
    /* A draw that only writes its targets is left out while its pipeline
     * builds, so nothing waits for a render pipeline; only compute ones
     * hold a batch (THUFUR_METAL_SYNC_PIPELINES=1 waits for both). */
    BOOL asyncPipelines;
    BOOL probeDraw, deferredDraw;
    uint64_t profileCalls, profileDrawNs, profileWaitNs;
    uint64_t profileTransformDraws, profileTransformVertices;
    uint64_t profileTransformWaitNs, profileQueueWaitNs, profileFenceWaitNs;
    uint64_t profileQueueStalls, profileBatchFlushes, profileBatchFlushDraws;
    uint64_t profileReadbackWaitNs, profileReadbackNs, profileReadbackBytes;
    uint64_t profileUploadWaitNs, profileUploadNs, profileUploadBytes;
}
/* Completion notification and frontend teardown may overlap. */
@property(atomic, strong) MetalJob *job;
@end

#include "memory-internal.h"
#include "submission-internal.h"
#include "pipelines-internal.h"
#include "surfaces-internal.h"
#include "geometry-internal.h"
#endif
