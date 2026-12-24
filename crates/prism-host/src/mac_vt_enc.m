#import <Foundation/Foundation.h>
#import <VideoToolbox/VideoToolbox.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <stdint.h>
#import <stdlib.h>
#import <string.h>

typedef struct {
    VTCompressionSessionRef session;
    uint32_t width;
    uint32_t height;
    uint32_t fps;
    CMTime first_pts;
    uint8_t* out_buf;
    size_t out_len;
    size_t out_cap;
    int out_is_kf;
    int out_ready;
} PrismVtEnc;

static void append_bytes(PrismVtEnc* enc, const uint8_t* data, size_t len) {
    if (!data || len == 0) return;
    if (enc->out_len + len > enc->out_cap) {
        size_t next = (enc->out_len + len) * 2;
        if (next < 262144) next = 262144;
        uint8_t* p = (uint8_t*)realloc(enc->out_buf, next);
        if (!p) return;
        enc->out_buf = p;
        enc->out_cap = next;
    }
    memcpy(enc->out_buf + enc->out_len, data, len);
    enc->out_len += len;
}

static void vt_output_callback(
    void* outputCallbackRefCon,
    void* sourceFrameRefCon,
    OSStatus status,
    VTEncodeInfoFlags infoFlags,
    CMSampleBufferRef sampleBuffer
) {
    (void)sourceFrameRefCon;
    (void)infoFlags;
    PrismVtEnc* enc = (PrismVtEnc*)outputCallbackRefCon;
    if (!enc || status != noErr || !sampleBuffer || !CMSampleBufferDataIsReady(sampleBuffer)) {
        return;
    }

    enc->out_len = 0;
    enc->out_is_kf = 0;

    static const uint8_t start_code[4] = {0, 0, 0, 1};

    // Detect keyframe
    int is_kf = 1;
    CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, false);
    if (attachments && CFArrayGetCount(attachments) > 0) {
        CFDictionaryRef dict = (CFDictionaryRef)CFArrayGetValueAtIndex(attachments, 0);
        if (dict && CFDictionaryContainsKey(dict, kCMSampleAttachmentKey_NotSync)) {
            CFBooleanRef notSync = (CFBooleanRef)CFDictionaryGetValue(dict, kCMSampleAttachmentKey_NotSync);
            if (notSync == kCFBooleanTrue) {
                is_kf = 0;
            }
        }
    }
    enc->out_is_kf = is_kf;

    // Prepend Annex-B VPS / SPS / PPS parameter sets on every keyframe
    if (is_kf) {
        CMFormatDescriptionRef fmt = CMSampleBufferGetFormatDescription(sampleBuffer);
        if (fmt) {
            size_t ps_count = 0;
            if (CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(fmt, 0, NULL, NULL, &ps_count, NULL) == noErr) {
                for (size_t i = 0; i < ps_count; i++) {
                    const uint8_t* ps_ptr = NULL;
                    size_t ps_size = 0;
                    if (CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(fmt, i, &ps_ptr, &ps_size, NULL, NULL) == noErr && ps_ptr && ps_size > 0) {
                        append_bytes(enc, start_code, 4);
                        append_bytes(enc, ps_ptr, ps_size);
                    }
                }
            }
        }
    }

    // Convert HVCC 4-byte length-prefixed NALUs to Annex-B
    CMBlockBufferRef dataBuf = CMSampleBufferGetDataBuffer(sampleBuffer);
    if (!dataBuf) return;
    size_t totalLen = 0;
    char* dataPtr = NULL;
    if (CMBlockBufferGetDataPointer(dataBuf, 0, NULL, &totalLen, &dataPtr) != kCMBlockBufferNoErr || !dataPtr) {
        return;
    }

    size_t offset = 0;
    while (offset + 4 <= totalLen) {
        uint32_t naluLen = ((uint32_t)(uint8_t)dataPtr[offset] << 24) |
                           ((uint32_t)(uint8_t)dataPtr[offset + 1] << 16) |
                           ((uint32_t)(uint8_t)dataPtr[offset + 2] << 8) |
                           ((uint32_t)(uint8_t)dataPtr[offset + 3]);
        offset += 4;
        if (naluLen == 0 || offset + naluLen > totalLen) break;
        append_bytes(enc, start_code, 4);
        append_bytes(enc, (const uint8_t*)(dataPtr + offset), naluLen);
        offset += naluLen;
    }
    enc->out_ready = (enc->out_len > 0) ? 1 : 0;
}

void* prism_vt_enc_create(uint32_t width, uint32_t height, uint32_t fps, uint32_t bitrate_kbps) {
    @autoreleasepool {
        if (width < 64 || height < 64) return NULL;
        PrismVtEnc* enc = (PrismVtEnc*)calloc(1, sizeof(PrismVtEnc));
        if (!enc) return NULL;
        enc->width = width;
        enc->height = height;
        enc->fps = (fps >= 15 && fps <= 240) ? fps : 60;

        NSDictionary* srcAttrs = @{
            (id)kCVPixelBufferPixelFormatTypeKey: @(kCVPixelFormatType_32BGRA),
            (id)kCVPixelBufferWidthKey: @(width),
            (id)kCVPixelBufferHeightKey: @(height),
            (id)kCVPixelBufferIOSurfacePropertiesKey: @{},
        };

        OSStatus st = VTCompressionSessionCreate(
            kCFAllocatorDefault,
            (int32_t)width,
            (int32_t)height,
            kCMVideoCodecType_HEVC,
            NULL,
            (__bridge CFDictionaryRef)srcAttrs,
            NULL,
            vt_output_callback,
            enc,
            &enc->session
        );
        if (st != noErr || !enc->session) {
            free(enc);
            return NULL;
        }

        VTSessionSetProperty(enc->session, kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
        VTSessionSetProperty(enc->session, kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse);
        VTSessionSetProperty(enc->session, kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_HEVC_Main_AutoLevel);
        VTSessionSetProperty(enc->session, kVTCompressionPropertyKey_ExpectedFrameRate, (__bridge CFNumberRef)@(enc->fps));
        VTSessionSetProperty(enc->session, kVTCompressionPropertyKey_MaxKeyFrameInterval, (__bridge CFNumberRef)@(enc->fps * 2));
        VTSessionSetProperty(enc->session, kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, (__bridge CFNumberRef)@(2.0));

        int64_t bps = (int64_t)((bitrate_kbps < 2000 ? 2000 : bitrate_kbps) * 1000ULL);
        VTSessionSetProperty(enc->session, kVTCompressionPropertyKey_AverageBitRate, (__bridge CFNumberRef)@(bps));
        // Tight burst ceiling (1.5x over 1s) to prevent Wi-Fi bufferbloat
        NSArray* limits = @[@((double)(bps * 3 / 16)), @(1.0)];
        VTSessionSetProperty(enc->session, kVTCompressionPropertyKey_DataRateLimits, (__bridge CFArrayRef)limits);

        VTCompressionSessionPrepareToEncodeFrames(enc->session);
        return (void*)enc;
    }
}

int prism_vt_enc_encode(
    void* handle,
    const uint8_t* bgra,
    uint32_t width,
    uint32_t height,
    int force_kf,
    const uint8_t** out_ptr,
    size_t* out_len,
    int* out_is_kf
) {
    if (!handle || !bgra || !out_ptr || !out_len || !out_is_kf) return -1;
    PrismVtEnc* enc = (PrismVtEnc*)handle;
    if (width != enc->width || height != enc->height) return -2;

    @autoreleasepool {
        CVPixelBufferRef pb = NULL;
        CVPixelBufferPoolRef pool = VTCompressionSessionGetPixelBufferPool(enc->session);
        CVReturn cvr = kCVReturnError;
        if (pool) {
            cvr = CVPixelBufferPoolCreatePixelBuffer(kCFAllocatorDefault, pool, &pb);
        }
        if (cvr != kCVReturnSuccess || !pb) {
            NSDictionary* attrs = @{ (id)kCVPixelBufferIOSurfacePropertiesKey: @{} };
            cvr = CVPixelBufferCreate(
                kCFAllocatorDefault,
                width,
                height,
                kCVPixelFormatType_32BGRA,
                (__bridge CFDictionaryRef)attrs,
                &pb
            );
        }
        if (cvr != kCVReturnSuccess || !pb) return -3;

        if (CVPixelBufferLockBaseAddress(pb, 0) != kCVReturnSuccess) {
            CVPixelBufferRelease(pb);
            return -4;
        }
        uint8_t* dst = (uint8_t*)CVPixelBufferGetBaseAddress(pb);
        size_t bpr = CVPixelBufferGetBytesPerRow(pb);
        size_t rowBytes = (size_t)width * 4;
        if (bpr == rowBytes) {
            memcpy(dst, bgra, rowBytes * height);
        } else {
            for (uint32_t y = 0; y < height; y++) {
                memcpy(dst + y * bpr, bgra + y * rowBytes, rowBytes);
            }
        }
        CVPixelBufferUnlockBaseAddress(pb, 0);

        NSDictionary* frameProps = force_kf ? @{ (id)kVTEncodeFrameOptionKey_ForceKeyFrame: @YES } : nil;
        // Frame arrival varies with desktop activity and the viewer's refresh rate.
        // Use elapsed host time so rate control sees the real spacing between frames.
        CMTime now = CMClockGetTime(CMClockGetHostTimeClock());
        if (!CMTIME_IS_VALID(enc->first_pts)) enc->first_pts = now;
        CMTime pts = CMTimeSubtract(now, enc->first_pts);
        CMTime dur = kCMTimeInvalid;

        enc->out_ready = 0;
        enc->out_len = 0;
        VTEncodeInfoFlags flags = 0;
        OSStatus st = VTCompressionSessionEncodeFrame(
            enc->session,
            pb,
            pts,
            dur,
            (__bridge CFDictionaryRef)frameProps,
            NULL,
            &flags
        );
        CVPixelBufferRelease(pb);
        if (st != noErr) return -5;

        VTCompressionSessionCompleteFrames(enc->session, kCMTimeInvalid);
        if (!enc->out_ready || enc->out_len == 0) return 0;

        *out_ptr = enc->out_buf;
        *out_len = enc->out_len;
        *out_is_kf = enc->out_is_kf;
        return 1;
    }
}

void prism_vt_enc_destroy(void* handle) {
    if (!handle) return;
    PrismVtEnc* enc = (PrismVtEnc*)handle;
    if (enc->session) {
        VTCompressionSessionInvalidate(enc->session);
        CFRelease(enc->session);
        enc->session = NULL;
    }
    if (enc->out_buf) {
        free(enc->out_buf);
        enc->out_buf = NULL;
    }
    free(enc);
}
