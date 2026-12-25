#include "draw-internal.h"

static int draw_encode_contents(MetalDraw *s, MetalDrawPass *pass)
{
    const float noPlanes[6][4] = {0};
    const float (*emptyPlanes)[4] = noPlanes;
    const float *vuValues = s->vu, *puValues = s->pu, *clipValues = s->clip;
    id<MTLTexture> const *sampleTextures = s->pixelSamples,
                         *coverage = s->pixelCoverage;
    id<MTLSamplerState> const *sampling = s->pixelSamplers;
    float biasConstant = s->nativeBias[0], biasSlope = s->nativeBias[1],
          biasLimit = s->nativeBias[2];
    id<MTLBuffer> statistics = s->statistics;
    NSMutableOrderedSet<id<MTLResource>> *captureResources = nil;
    if (s->capture) {
        captureResources = [NSMutableOrderedSet orderedSet];
        for (unsigned stage = 0; stage < 2; stage++) {
            [captureResources
                addObjectsFromArray:s->dxTables[stage].resources ?: @[]];
        }
    }
    MetalPrimitiveEncode encode = ^(id<MTLRenderCommandEncoder> render,
                                    const MetalPrimitive *p,
                                    const ThufurFragmentParams *fragment) {
      ThufurFragmentParams selected;
      const float *viewport = s->raster->viewport;
      float nearDepth = s->near, farDepth = s->far;
      MTLScissorRect bounds = p->bounds;
      if (s->vs->viewportOutput && s->raster->viewport_count) {
          const uint32_t *vertices = p->outputs.contents;
          uint32_t index =
              vertices[(size_t)p->first * (s->vs->outputBytes / 4) +
                       s->vs->viewportOutput - 1];
          if (index >= 16) {
              index = 0;
          }
          viewport = s->raster->viewports[index];
          if (!viewport[2] || !viewport[3]) {
              return;
          }
          nearDepth = viewport[4];
          farDepth = viewport[5];
          NSUInteger viewLeft = MIN(
              s->targetWidth, (uint32_t)MAX(0.0f, ceilf(viewport[0] - 0.5f)));
          NSUInteger viewTop = MIN(
              s->targetHeight, (uint32_t)MAX(0.0f, ceilf(viewport[1] - 0.5f)));
          NSUInteger viewRight =
              MIN(s->targetWidth,
                  (uint32_t)MAX((float)viewLeft,
                                ceilf(viewport[0] + viewport[2] - 0.5f)));
          NSUInteger viewBottom =
              MIN(s->targetHeight,
                  (uint32_t)MAX((float)viewTop,
                                ceilf(viewport[1] + viewport[3] - 0.5f)));
          viewLeft = MIN(MAX(viewLeft, bounds.x), viewRight);
          viewTop = MIN(MAX(viewTop, bounds.y), viewBottom);
          viewRight = MAX(viewLeft, MIN(viewRight, bounds.x + bounds.width));
          viewBottom = MAX(viewTop, MIN(viewBottom, bounds.y + bounds.height));
          bounds = (MTLScissorRect){viewLeft, viewTop, viewRight - viewLeft,
                                    viewBottom - viewTop};
          if (s->raster->scissor_enabled) {
              const int32_t *rect = s->raster->scissors[index];
              NSUInteger left = MIN(s->targetWidth, (uint32_t)MAX(0, rect[0]));
              NSUInteger top = MIN(s->targetHeight, (uint32_t)MAX(0, rect[1]));
              NSUInteger right =
                  MIN(s->targetWidth, MAX((int64_t)left, rect[2]));
              NSUInteger bottom =
                  MIN(s->targetHeight, MAX((int64_t)top, rect[3]));
              left = MIN(MAX(left, viewLeft), viewRight);
              top = MIN(MAX(top, viewTop), viewBottom);
              right = MAX(left, MIN(right, viewRight));
              bottom = MAX(top, MIN(bottom, viewBottom));
              bounds = (MTLScissorRect){left, top, right - left, bottom - top};
          }
          selected = *fragment;
          selected.depthClamp[0] = s->raster->clip_disabled ? nearDepth : 0;
          selected.depthClamp[1] = s->raster->clip_disabled ? farDepth : 1;
          selected.sampleDepth[0] = farDepth - nearDepth;
          selected.sampleDepth[1] = nearDepth;
          fragment = &selected;
      }
      if (!bounds.width || !bounds.height) {
          return;
      }
      ThufurFragmentParams spilled;
      if (s->ps->spillRegisters[0] != UINT32_MAX) {
          spilled = *fragment;
          spilled.spillLayout[1] = p->first;
          spilled.spillLayout[2] = p->type == MTLPrimitiveTypePoint  ? 1
                                   : p->type == MTLPrimitiveTypeLine ? 2
                                                                     : 3;
          fragment = &spilled;
          [render setFragmentBuffer:p->outputs offset:0 atIndex:5];
      }
      if (s->capture) {
          dx_use_bindings(render, captureResources.array);
      }
      if (s->splitForced) {
          const uint32_t pass[4] = {s->targetWidth,
                                    s->splitPass % s->splitSets * s->samples,
                                    s->splitPass / s->splitSets, 0};
          [render setFragmentBuffer:s->split offset:0 atIndex:28];
          [render setFragmentBytes:pass length:sizeof(pass) atIndex:29];
      }
      if (s->classes[0]) {
          [render setVertexBytes:s->classes[0].bytes
                          length:s->classes[0].length
                         atIndex:15];
      }
      if (s->classes[1]) {
          [render setFragmentBytes:s->classes[1].bytes
                            length:s->classes[1].length
                           atIndex:15];
      }
      for (unsigned stage = 0; stage < 2; stage++) {
          dx_use_bindings(render, s->memoryTables[stage].resources);
          dx_use_writes(render, s->memoryTables[stage].writes);
          dx_use_writes(render, s->dxTables[stage].writes);
      }
      if (s->memoryTables[0]) {
          [render setVertexBuffer:s->memoryTables[0].buffer
                           offset:s->memoryTables[0].bufferOffset
                          atIndex:14];
      }
      if (s->memoryTables[1]) {
          [render setFragmentBuffer:s->memoryTables[1].buffer
                             offset:s->memoryTables[1].bufferOffset
                            atIndex:14];
      }
      [render setDepthClipMode:s->raster->clip_disabled ? MTLDepthClipModeClamp
                                                        : MTLDepthClipModeClip];
      [render setViewport:(MTLViewport){viewport ? viewport[0] : s->raster->x,
                                        viewport ? viewport[1] : s->raster->y,
                                        viewport ? viewport[2] : s->width,
                                        viewport ? viewport[3] : s->height,
                                        s->shaderDepth ? 0 : nearDepth,
                                        s->shaderDepth ? 1 : farDepth}];
      BOOL triangle = p->type == MTLPrimitiveTypeTriangle ||
                      p->type == MTLPrimitiveTypeTriangleStrip;
      [render setDepthBias:triangle ? biasConstant : 0
                slopeScale:triangle ? biasSlope : 0
                     clamp:triangle ? biasLimit : 0];
      if (!s->retained) {
          if (s->vs->booleanMask) {
              uint32_t booleans = s->raster->vertex_booleans;
              [render setVertexBytes:&booleans
                              length:sizeof(booleans)
                             atIndex:4];
          }
          if (s->vs->integerMask) {
              [render setVertexBytes:s->vi
                              length:64 * sizeof(uint32_t)
                             atIndex:6];
          }
          if (s->vs->uniformCount) {
              [render setVertexBytes:vuValues
                              length:s->vs->uniformCount * 16
                             atIndex:0];
          }
          if (s->pulled) {
              [render setVertexBytes:&s->fetch->layout
                              length:sizeof(s->fetch->layout)
                             atIndex:2];
              for (unsigned i = 0; i < s->fetch->layout.count; i++) {
                  if (s->fetch->buffers[i]) {
                      [render useResource:s->fetch->buffers[i]
                                    usage:MTLResourceUsageRead
                                   stages:MTLRenderStageVertex];
                  }
              }
              if (s->dxTables[0]) {
                  [render setVertexBuffer:s->dxTables[0].buffer
                                   offset:s->dxTables[0].bufferOffset
                                  atIndex:9];
              }
              if (s->vs->samplerMask) {
                  [render setVertexBytes:&s->vertexTextures.params
                                  length:sizeof(s->vertexTextures.params)
                                 atIndex:9];
                  for (unsigned i = 0; i < 4; i++) {
                      if (s->vs->samplerMask & (1u << i)) {
                          [render setVertexTexture:s->vertexTextures.images[i]
                                           atIndex:i];
                          [render setVertexTexture:s->vertexTextures.coverage[i]
                                           atIndex:i + 4];
                          [render setVertexSamplerState:s->vertexTextures
                                                            .samplers[i]
                                                atIndex:i];
                      }
                  }
              }
          } else if (s->inlineAttributes && s->packedBytes) {
              [render setVertexBytes:s->values length:s->packedBytes atIndex:1];
          } else if (!s->inlineAttributes) {
              [render setVertexBuffer:s->attributes offset:0 atIndex:1];
          }
          MetalVertexParams vertex_params = {.fixed = s->raster->fixed_vertex,
                                             .rasterSamples = s->rasterSamples,
                                             .rasterAntialias = s->antialias,
                                             .layers = s->layers};
          memcpy(vertex_params.clip, clipValues, sizeof(vertex_params.clip));
          [render setVertexBytes:&vertex_params
                          length:sizeof(vertex_params)
                         atIndex:3];
      }
      if (s->ps->uniformCount) {
          [render setFragmentBytes:puValues
                            length:s->ps->uniformCount * 16
                           atIndex:0];
      }
      if (s->ps->booleanMask) {
          uint32_t booleans = s->raster->pixel_booleans;
          [render setFragmentBytes:&booleans length:sizeof(booleans) atIndex:4];
      }
      if (s->ps->integerMask) {
          [render setFragmentBytes:s->pi
                            length:64 * sizeof(uint32_t)
                           atIndex:6];
      }
      if (s->ds.stencilTexture) {
          [render setStencilFrontReferenceValue:s->depth->reference
                             backReferenceValue:s->depth->back_reference];
      }
      [render setBlendColorRed:fragment->color[0]
                         green:fragment->color[1]
                          blue:fragment->color[2]
                         alpha:fragment->color[3]];
      MetalPipeline *program = p->program;
      if (s->vs->layerOutput && s->primitives) {
          unsigned slot = p->type == MTLPrimitiveTypePoint ? 0
                          : p->type == MTLPrimitiveTypeLine ||
                                  p->type == MTLPrimitiveTypeLineStrip
                              ? 1
                              : 2;
          program = program == s->noColorProgram ? s->topologyNoColor[slot]
                    : program == s->captured.earlyProgram
                        ? s->topologyEarly[slot]
                        : s->topologyPrograms[slot];
      }
      [render setRenderPipelineState:pipeline_state(program)];
      if (p->depth) {
          [render setDepthStencilState:p->depth];
      }
      [render setVertexBuffer:p->outputs offset:0 atIndex:5];
      [render setVertexBytes:p->planes ?: emptyPlanes
                      length:sizeof(noPlanes)
                     atIndex:7];
      [render setVertexBytes:&p->endpoint length:sizeof(p->endpoint) atIndex:8];
      [render setFragmentBytes:fragment length:sizeof(*fragment) atIndex:1];
      if (statistics) {
          [render setFragmentBuffer:statistics offset:0 atIndex:7];
      }
      if (s->fetch && s->fetch->params) {
          [render setFragmentBuffer:s->fetch->params offset:0 atIndex:2];
      } else if (s->fetch) {
          [render setFragmentBytes:s->fetch->counts
                            length:sizeof(s->fetch->counts)
                           atIndex:2];
      } else {
          [render setFragmentBytes:emptyPlanes length:16 atIndex:2];
      }
      [render setCullMode:p->cull];
      [render setFrontFacingWinding:p->winding];
      [render setTriangleFillMode:p->fill];
      [render setScissorRect:bounds];
      if (s->dxTables[1]) {
          [render setFragmentBuffer:s->dxTables[1].buffer
                             offset:s->dxTables[1].bufferOffset
                            atIndex:9];
      }
      for (unsigned i = 0; i < 16; i++) {
          if (s->ps->samplerMask & (1u << i)) {
              [render setFragmentTexture:sampleTextures[i] atIndex:i];
              [render setFragmentTexture:coverage[i] atIndex:i + 16];
              [render setFragmentSamplerState:sampling[i] atIndex:i];
          }
      }
    };
    MTLCullMode cull = s->raster->cull_face == 2   ? MTLCullModeFront
                       : s->raster->cull_face == 1 ? MTLCullModeNone
                                                   : MTLCullModeBack;
    MTLWinding winding = s->raster->front_winding == 2
                             ? MTLWindingCounterClockwise
                             : MTLWindingClockwise;
    int status;
    if (s->pulled) {
        const ThufurVertexFetch *fetch = s->vertices;
        uint32_t topology = s->topology;
        BOOL strip = s->fetch->direct && (topology == 4 || topology == 5);
        MetalPrimitive primitive = {
            .type = topology == 4   ? (strip ? MTLPrimitiveTypeLineStrip
                                             : MTLPrimitiveTypeLine)
                    : topology == 5 ? (strip ? MTLPrimitiveTypeTriangleStrip
                                             : MTLPrimitiveTypeTriangle)
                    : topology == 3 ? MTLPrimitiveTypeLine
                                    : MTLPrimitiveTypeTriangle,
            .depth = s->native,
            .program = s->program,
            .cull = cull,
            .winding = winding,
            .bounds = s->bounds,
        };
        encode(pass->render, &primitive, &s->params);
        if (s->fetch->indices && !s->fetch->arguments) {
            unsigned width = strip                                    ? 1
                             : primitive.type == MTLPrimitiveTypeLine ? 2
                                                                      : 3;
            [pass->render drawIndexedPrimitives:primitive.type
                                     indexCount:fetch->count / width * width
                                      indexType:fetch->index_width == 2
                                                    ? MTLIndexTypeUInt16
                                                    : MTLIndexTypeUInt32
                                    indexBuffer:s->fetch->indices
                              indexBufferOffset:s->fetch->indexOffset
                                  instanceCount:fetch->instances
                                     baseVertex:fetch->base_vertex
                                   baseInstance:(uint64_t)fetch->base_instance +
                                                fetch->instance_offset];
        } else if (s->fetch->indices) {
            [pass->render drawIndexedPrimitives:primitive.type
                                      indexType:MTLIndexTypeUInt32
                                    indexBuffer:s->fetch->indices
                              indexBufferOffset:s->fetch->indexOffset
                                 indirectBuffer:s->fetch->arguments
                           indirectBufferOffset:16];
        } else {
            [pass->render drawPrimitives:primitive.type
                             vertexStart:fetch->first
                             vertexCount:fetch->count
                           instanceCount:fetch->instances
                            baseInstance:(uint64_t)fetch->base_instance +
                                         fetch->instance_offset];
        }
        status = 0;
    } else if (s->geometry.arguments) {
        MetalPrimitive primitive = {
            .type = s->geometry.primitiveWidth == 1 ? MTLPrimitiveTypePoint
                    : s->geometry.primitiveWidth == 2
                        ? MTLPrimitiveTypeLine
                        : MTLPrimitiveTypeTriangle,
            .outputs = s->geometry.outputs,
            .depth = s->native,
            .program = s->program,
            .cull = cull,
            .winding = winding,
            .bounds = s->bounds,
        };
        encode(pass->render, &primitive, &s->params);
        if (s->geometry.indices) {
            [pass->render drawIndexedPrimitives:primitive.type
                                      indexType:MTLIndexTypeUInt32
                                    indexBuffer:s->geometry.indices
                              indexBufferOffset:s->geometry.indexOffset
                                 indirectBuffer:s->geometry.arguments
                           indirectBufferOffset:s->geometry.argumentOffset];
        } else {
            [pass->render drawPrimitives:primitive.type
                          indirectBuffer:s->geometry.arguments
                    indirectBufferOffset:s->geometry.argumentOffset];
        }
        status = 0;
    } else {
        status = draw_primitives(
            s->vertexCount, s->vs->outputBytes / 4, s->raster,
            s->point_coordinates, s->native, s->pointDepth, s->backDepth,
            s->depth->two_sided, &s->params, s->program, s->noColorProgram,
            s->plan.endpoints || s->polygonSlope
                ? s->geometry.positions.contents
                : NULL,
            s->far - s->near, &s->geometry, s->bounds,
            ^int(const MetalPrimitive *p,
                 const ThufurFragmentParams *fragment) {
              if (s->capture) {
                  const float (*positions)[4] =
                      p->outputs == s->geometry.outputs
                          ? s->geometry.positions.contents
                          : NULL;
                  return color_primitive(s->r, &pass->captured, s->target,
                                         s->ds, p, fragment, positions, encode);
              }
              encode(pass->render, p, fragment);
              [pass->render drawPrimitives:p->type
                               vertexStart:p->first
                               vertexCount:p->count];
              return 0;
            });
    }
    return status;
}

/* A deferred draw owns a snapshot of every borrowed input encoding reads,
 * including constants and viewport state. */
@interface MetalDeferredDraw : NSObject {
  @public
    MetalDraw draw;
    ThufurRasterState raster;
    ThufurDepthStencilState depth;
    ThufurVertexFetch vertices;
    MetalFetch fetch;
    ThufurLineState lines;
    NSData *primitives, *coordinates, *viewport, *vu, *pu, *vi, *pi;
    BOOL visibility;
    uint64_t visibilityOffset;
}
@end
@implementation MetalDeferredDraw
@end

/* Under THUFUR_METAL_ENCODER_STATUS a failed command buffer's report lists
 * the signposts of the encoder it hung in: each draw's shaders by their
 * source hashes. */
static int draw_encode_marked(MetalDraw *s, MetalDrawPass *pass)
{
    if (metal_encoder_status) {
        [pass->render
            insertDebugSignpost:
                [NSString stringWithFormat:@"draw vs %08lx ps %08lx gs %08lx",
                                           (unsigned long)s->vs.source.hash,
                                           (unsigned long)s->ps.source.hash,
                                           (unsigned long)s->gs.source.hash]];
    }
    return draw_encode_contents(s, pass);
}

static int defer_contents(MetalDraw *s, MetalDrawPass *pass)
{
    if (!s->r->encoding.indirect) {
        s->r->encoding.indirect = [NSMutableOrderedSet orderedSet];
    }
    for (unsigned stage = 0; stage < 2; stage++) {
        [s->r->encoding.indirect
            addObjectsFromArray:s->dxTables[stage].resources ?: @[]];
    }
    MetalDeferredDraw *deferred = [MetalDeferredDraw new];
    MetalDraw *saved = &deferred->draw;
    if (!s->retained && s->inlineAttributes && s->packedBytes) {
        id<MTLBuffer> attributes = working_input(
            s->r, s->values, s->packedBytes, MTLResourceStorageModeShared);
        if (!attributes) {
            return -3;
        }
        s->attributes = attributes;
        s->inlineAttributes = NO;
    }
    *saved = *s;
    saved->r = nil;
    saved->smallAttributes = NULL;
    saved->draw = NULL;
    ThufurRasterState *raster = &deferred->raster;
    *raster = *s->raster;
    if (raster->viewport) {
        deferred->viewport = [NSData dataWithBytes:raster->viewport
                                            length:4 * sizeof(float)];
        raster->viewport = deferred->viewport.bytes;
    }
    if (raster->primitive_types) {
        deferred->primitives = [NSData dataWithBytes:raster->primitive_types
                                              length:s->vertexCount / 3];
        raster->primitive_types = deferred->primitives.bytes;
    }
    if (raster->lines) {
        deferred->lines = *raster->lines;
        raster->lines = &deferred->lines;
    }
    saved->raster = raster;
    deferred->depth = *s->depth;
    saved->depth = &deferred->depth;
    saved->expansion = NULL;
    if (s->vertices) {
        deferred->vertices = *s->vertices;
        saved->vertices = &deferred->vertices;
    }
    if (s->fetch) {
        deferred->fetch = *s->fetch;
        deferred->fetch.assemble = nil;
        saved->fetch = &deferred->fetch;
    }
    if (s->point_coordinates) {
        deferred->coordinates = [NSData dataWithBytes:s->point_coordinates
                                               length:s->vertexCount / 3 * 16];
        saved->point_coordinates = deferred->coordinates.bytes;
    }
    if (!s->retained && s->vs->uniformCount) {
        deferred->vu = [NSData dataWithBytes:s->vu
                                      length:s->vs->uniformCount * 16];
        saved->vu = (float *)deferred->vu.bytes;
    }
    if (s->ps->uniformCount) {
        deferred->pu = [NSData dataWithBytes:s->pu
                                      length:s->ps->uniformCount * 16];
        saved->pu = (float *)deferred->pu.bytes;
    }
    if (s->vs->integerMask) {
        deferred->vi = [NSData dataWithBytes:s->vi
                                      length:64 * sizeof(uint32_t)];
        saved->vi = deferred->vi.bytes;
    }
    if (s->ps->integerMask) {
        deferred->pi = [NSData dataWithBytes:s->pi
                                      length:64 * sizeof(uint32_t)];
        saved->pi = deferred->pi.bytes;
    }
    deferred->visibility = pass->visibility;
    deferred->visibilityOffset = pass->visibilityOffset;
    if (s->fetch && s->fetch->assemble) {
        [s->r->encoding.fetches addObject:s->fetch->assemble];
    }
    [s->r->encoding.draws addObject:deferred];
    return 0;
}

/* Every pipeline a draw may encode with. */
static unsigned draw_programs(const MetalDraw *s,
                              MetalPipeline *__unsafe_unretained out[12])
{
    MetalPipeline *programs[] = {s->program,
                                 s->noColorProgram,
                                 s->captured.earlyProgram,
                                 s->topologyPrograms[0],
                                 s->topologyPrograms[1],
                                 s->topologyPrograms[2],
                                 s->topologyNoColor[0],
                                 s->topologyNoColor[1],
                                 s->topologyNoColor[2],
                                 s->topologyEarly[0],
                                 s->topologyEarly[1],
                                 s->topologyEarly[2]};
    unsigned count = 0;
    for (unsigned i = 0; i < sizeof(programs) / sizeof(*programs); i++) {
        if (programs[i]) {
            out[count++] = programs[i];
        }
    }
    return count;
}

/* Whether every pipeline a draw may encode with is built, once they are. */
static BOOL programs_built(const MetalDraw *s)
{
    MetalPipeline *__unsafe_unretained programs[12];
    unsigned count = draw_programs(s, programs);
    for (unsigned i = 0; i < count; i++) {
        if (!pipeline_state(programs[i])) {
            return NO;
        }
    }
    return YES;
}

/* Whether every pipeline a draw may encode with has finished building. */
static BOOL programs_ready(const MetalDraw *s)
{
    MetalPipeline *__unsafe_unretained programs[12];
    unsigned count = draw_programs(s, programs);
    for (unsigned i = 0; i < count; i++) {
        if (dispatch_group_wait(programs[i]->built, DISPATCH_TIME_NOW)) {
            return NO;
        }
    }
    return YES;
}

BOOL draw_ready(const MetalDraw *s)
{
    return !s->r->asyncPipelines || programs_ready(s);
}

BOOL draw_built(id object)
{
    MetalDeferredDraw *deferred = object;
    return programs_built(&deferred->draw);
}

/* Whether the calling thread is the adapter's, which holds the lock every
 * guest register access takes, so that only a job or a queued draw waits
 * long for a build. */
static BOOL on_adapter(MetalContext *r)
{
    return pthread_equal(pthread_self(), r->drawThread);
}

/* Whether a draw is left out while one of its pipelines still builds, as a
 * native driver would only stall for: a frame misses what it draws, its
 * writes and what a query counts of it. A started batch that waited held
 * the render node until Windows reset the engine. Work off the adapter's
 * thread waits out a build's patience first, which keeps what builds in
 * milliseconds, as every desktop shader does: a toolkit draws a cached
 * texture once and never repairs it. The adapter's thread never waits: its
 * short waits added up pass by pass to seconds, and every guest register
 * access waited with them. Only a stream-output capture, whose vertices
 * later draws read, always waits. */
static BOOL left_out(MetalContext *r, const MetalDraw *s)
{
    if (!r || !r->asyncPipelines || s->capture) {
        return NO;
    }
    BOOL adapter = on_adapter(r);
    MetalPipeline *__unsafe_unretained programs[12];
    unsigned count = draw_programs(s, programs);
    for (unsigned i = 0; i < count; i++) {
        if (dispatch_group_wait(programs[i]->built,
                                adapter ? DISPATCH_TIME_NOW
                                        : programs[i]->patience)) {
            return YES;
        }
    }
    return NO;
}

BOOL draw_optional(MetalContext *r, id object)
{
    MetalDeferredDraw *deferred = object;
    return left_out(r, &deferred->draw);
}

void draw_replay(id object, id<MTLRenderCommandEncoder> render)
{
    MetalDeferredDraw *deferred = object;
    if (deferred->visibility) {
        [render setVisibilityResultMode:MTLVisibilityResultModeCounting
                                 offset:deferred->visibilityOffset];
    }
    MetalDrawPass encoded = {.render = render};
    draw_encode_marked(&deferred->draw, &encoded);
}

int draw_encode(MetalDraw *s)
{
    /* A draw a job or the draw queue records waits here for its small
     * pipelines, so that the pass that later ends on the adapter's thread
     * finds them built. */
    if (s->r && s->r->asyncPipelines && !on_adapter(s->r) &&
        !programs_ready(s)) {
        /* A queued draw says it waits, so the adapter yields to it. */
        defer_draw(s->r);
        left_out(s->r, s);
    }
    s->statistics = query_statistics_buffer(s->r);
    if (s->expansion) {
        s->vertices = s->expansion->fetch;
        s->topology = s->expansion->topology;
    }
    MetalDrawPass pass = {0};
    int status = draw_begin_pass(s, &pass);
    if (status) {
        return status;
    }
    if (pass.deferred) {
        status = defer_contents(s, &pass);
    } else if (left_out(s->r, s)) {
        /* A pass encoded as it goes leaves the draw out too: a queued draw
         * that waited here held the adapter's thread at its join for
         * seconds, and Windows reset the engine. */
        s->r->pipelineSkips++;
    } else {
        status = programs_built(s) ? draw_encode_marked(s, &pass) : -4;
    }
    return draw_end_pass(s, &pass, status);
}
