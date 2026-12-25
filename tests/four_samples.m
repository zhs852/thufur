// SPDX-License-Identifier: GPL-3.0-or-later
// The Metal backend, which this library re-exports, on a GPU of at most four
// samples and without atomics on cubes, as before Apple10. Asking for either
// aborts.
#import <Metal/Metal.h>
#import <objc/runtime.h>

static IMP replace(Class class, SEL selector, id block)
{
    Method method = class_getInstanceMethod(class, selector);
    IMP old = method_getImplementation(method);
    class_replaceMethod(class, selector, imp_implementationWithBlock(block),
                        method_getTypeEncoding(method));
    return old;
}

static void limit(Class class, SEL selector)
{
    typedef void (*Setter)(id, SEL, NSUInteger);
    __block Setter old =
        (Setter)replace(class, selector, ^(id self, NSUInteger count) {
          if (count > 4) {
              fprintf(stderr, "four_samples: %lu samples\n",
                      (unsigned long)count);
              abort();
          }
          old(self, selector, count);
        });
}

__attribute__((constructor)) static void start(void)
{
    Class device = object_getClass(MTLCreateSystemDefaultDevice());
    SEL samples = @selector(supportsTextureSampleCount:);
    replace(device, samples, ^BOOL(id self, NSUInteger count) {
      (void)self;
      return count == 1 || count == 2 || count == 4;
    });
    typedef BOOL (*Query)(id, SEL, MTLGPUFamily);
    SEL family = @selector(supportsFamily:);
    __block Query old =
        (Query)replace(device, family, ^BOOL(id self, MTLGPUFamily value) {
          return (value <= MTLGPUFamilyApple9 || value > 2000) &&
                 old(self, family, value);
        });
    typedef id (*Maker)(id, SEL, MTLTextureDescriptor *);
    SEL make = @selector(newTextureWithDescriptor:);
    __block Maker made =
        (Maker)replace(device, make, ^id(id self, MTLTextureDescriptor *d) {
          if (d.textureType == MTLTextureTypeCube &&
              (d.usage & MTLTextureUsageShaderAtomic)) {
              fprintf(stderr, "four_samples: atomics on a cube\n");
              abort();
          }
          return made(self, make, d);
        });
    limit(object_getClass([MTLTextureDescriptor new]),
          @selector(setSampleCount:));
    limit(object_getClass([MTLRenderPipelineDescriptor new]),
          @selector(setRasterSampleCount:));
    limit(object_getClass([MTLRenderPassDescriptor new]),
          @selector(setDefaultRasterSampleCount:));
}
