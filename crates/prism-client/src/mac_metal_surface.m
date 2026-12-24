#import <CoreVideo/CoreVideo.h>
#import <IOSurface/IOSurface.h>
#import <Metal/Metal.h>
#include <stdint.h>

// Creates a zero-copy id<MTLTexture> backed directly by a CVPixelBuffer's IOSurface.
// Returns a +1 retained MTLTexture pointer (transferred to Rust `metal::Texture::from_ptr`),
// or NULL if the CVPixelBuffer is not IOSurface-backed.
void *prism_metal_texture_from_cvpixelbuffer(
    void *mtl_device_ptr,
    void *cv_pixel_buffer_ptr,
    uint32_t width,
    uint32_t height
) {
    if (!mtl_device_ptr || !cv_pixel_buffer_ptr || width == 0 || height == 0) {
        return NULL;
    }
    CVPixelBufferRef pb = (CVPixelBufferRef)cv_pixel_buffer_ptr;
    IOSurfaceRef surface = CVPixelBufferGetIOSurface(pb);
    if (!surface) {
        return NULL;
    }

    @autoreleasepool {
        id<MTLDevice> device = (__bridge id<MTLDevice>)mtl_device_ptr;
        MTLTextureDescriptor *desc =
            [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatBGRA8Unorm
                                                               width:(NSUInteger)width
                                                              height:(NSUInteger)height
                                                           mipmapped:NO];
        desc.usage = MTLTextureUsageShaderRead;
        desc.storageMode = MTLStorageModeShared;

        id<MTLTexture> tex = [device newTextureWithDescriptor:desc
                                                    iosurface:surface
                                                        plane:0];
        if (!tex) {
            return NULL;
        }
        return (__bridge_retained void *)tex;
    }
}
