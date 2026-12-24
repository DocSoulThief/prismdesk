#import <Foundation/Foundation.h>
#import <AppKit/AppKit.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <CoreGraphics/CoreGraphics.h>
#import <CoreAudio/CoreAudio.h>
#import <IOKit/pwr_mgt/IOPMLib.h>
#import <pthread.h>
#import <stdint.h>
#import <stdlib.h>
#import <string.h>

// Global lock-protected stereo 48kHz i16 audio ring buffer fed by ScreenCaptureKit SCStreamOutputTypeAudio
#define PRISM_AUDIO_RING_CAP (48000 * 2) // 1 second of 48kHz stereo i16 samples
static pthread_mutex_t g_audio_lock = PTHREAD_MUTEX_INITIALIZER;
static int16_t g_audio_ring[PRISM_AUDIO_RING_CAP];
static size_t g_audio_rpos = 0;
static size_t g_audio_wpos = 0;
static size_t g_audio_count = 0;

static void prism_audio_ring_push(const int16_t* samples, size_t count) {
    if (!samples || count == 0) return;
    pthread_mutex_lock(&g_audio_lock);
    for (size_t i = 0; i < count; i++) {
        g_audio_ring[g_audio_wpos] = samples[i];
        g_audio_wpos = (g_audio_wpos + 1) % PRISM_AUDIO_RING_CAP;
        if (g_audio_count < PRISM_AUDIO_RING_CAP) {
            g_audio_count++;
        } else {
            g_audio_rpos = (g_audio_rpos + 1) % PRISM_AUDIO_RING_CAP;
        }
    }
    pthread_mutex_unlock(&g_audio_lock);
}

int prism_sck_pop_audio(int16_t* dst, int max_samples) {
    if (!dst || max_samples <= 0) return 0;
    pthread_mutex_lock(&g_audio_lock);
    size_t n = (size_t)max_samples;
    if (n > g_audio_count) n = g_audio_count;
    for (size_t i = 0; i < n; i++) {
        dst[i] = g_audio_ring[g_audio_rpos];
        g_audio_rpos = (g_audio_rpos + 1) % PRISM_AUDIO_RING_CAP;
    }
    g_audio_count -= n;
    pthread_mutex_unlock(&g_audio_lock);
    return (int)n;
}

static void prism_audio_ring_clear(void) {
    pthread_mutex_lock(&g_audio_lock);
    g_audio_rpos = 0;
    g_audio_wpos = 0;
    g_audio_count = 0;
    pthread_mutex_unlock(&g_audio_lock);
}

@interface PrismSckSession : NSObject <SCStreamOutput, SCStreamDelegate> {
@public
    SCStream* _stream;
    dispatch_queue_t _videoQueue;
    dispatch_queue_t _audioQueue;
    pthread_mutex_t _lock;
    CVPixelBufferRef _latest;
    uint32_t _width;
    uint32_t _height;
    uint64_t _seq;
    int _stopped;
    IOPMAssertionID _sleepAssertion;
    int _hasSleepAssertion;
}
@end

@implementation PrismSckSession

- (instancetype)init {
    self = [super init];
    if (self) {
        pthread_mutex_init(&_lock, NULL);
        _latest = NULL;
        _width = 0;
        _height = 0;
        _seq = 0;
        _stopped = 0;
        _sleepAssertion = 0;
        _hasSleepAssertion = 0;
        _videoQueue = dispatch_queue_create("com.prismdesk.sck.video", DISPATCH_QUEUE_SERIAL);
        _audioQueue = dispatch_queue_create("com.prismdesk.sck.audio", DISPATCH_QUEUE_SERIAL);
    }
    return self;
}

- (void)dealloc {
    pthread_mutex_lock(&_lock);
    if (_latest) CVPixelBufferRelease(_latest);
    pthread_mutex_unlock(&_lock);
    pthread_mutex_destroy(&_lock);
}

- (void)handleAudioSampleBuffer:(CMSampleBufferRef)sampleBuffer {
    if (!CMSampleBufferIsValid(sampleBuffer) || !CMSampleBufferDataIsReady(sampleBuffer)) {
        return;
    }
    CMFormatDescriptionRef fmt = CMSampleBufferGetFormatDescription(sampleBuffer);
    if (!fmt) return;
    const AudioStreamBasicDescription* asbd = CMAudioFormatDescriptionGetStreamBasicDescription(fmt);
    if (!asbd || asbd->mChannelsPerFrame == 0) return;

    CMItemCount numFrames = CMSampleBufferGetNumSamples(sampleBuffer);
    if (numFrames <= 0 || numFrames > 8192) return;

    // Extract AudioBufferList (handles both non-interleaved Float32 & interleaved Float32/Int16)
    size_t ablSize = 0;
    CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sampleBuffer, &ablSize, NULL, 0, NULL, NULL, 0, NULL);
    if (ablSize == 0 || ablSize > 4096) return;

    uint8_t ablStorage[4096];
    AudioBufferList* abl = (AudioBufferList*)ablStorage;
    CMBlockBufferRef blockBuf = NULL;
    OSStatus st = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sampleBuffer,
        NULL,
        abl,
        ablSize,
        kCFAllocatorDefault,
        kCFAllocatorDefault,
        kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
        &blockBuf
    );
    if (st != noErr) {
        if (blockBuf) CFRelease(blockBuf);
        return;
    }

    int isFloat = (asbd->mFormatFlags & kAudioFormatFlagIsFloat) != 0;
    int isNonInterleaved = (asbd->mFormatFlags & kAudioFormatFlagIsNonInterleaved) != 0;
    int16_t tmp[4096];
    size_t outIdx = 0;

    if (isFloat && isNonInterleaved && abl->mNumberBuffers >= 1) {
        const float* ch0 = (const float*)abl->mBuffers[0].mData;
        const float* ch1 = (abl->mNumberBuffers >= 2 && abl->mBuffers[1].mData)
            ? (const float*)abl->mBuffers[1].mData
            : ch0;
        if (ch0) {
            CMItemCount maxF = (CMItemCount)(abl->mBuffers[0].mDataByteSize / sizeof(float));
            if (numFrames > maxF) numFrames = maxF;
            for (CMItemCount i = 0; i < numFrames; i++) {
                float l = ch0[i];
                float r = ch1[i];
                if (l > 1.0f) l = 1.0f; else if (l < -1.0f) l = -1.0f;
                if (r > 1.0f) r = 1.0f; else if (r < -1.0f) r = -1.0f;
                tmp[outIdx++] = (int16_t)(l * 32767.0f);
                tmp[outIdx++] = (int16_t)(r * 32767.0f);
                if (outIdx >= 4094) {
                    prism_audio_ring_push(tmp, outIdx);
                    outIdx = 0;
                }
            }
        }
    } else if (isFloat && !isNonInterleaved && abl->mNumberBuffers >= 1 && abl->mBuffers[0].mData) {
        const float* src = (const float*)abl->mBuffers[0].mData;
        uint32_t ch = asbd->mChannelsPerFrame;
        CMItemCount maxF = (CMItemCount)(abl->mBuffers[0].mDataByteSize / (sizeof(float) * ch));
        if (numFrames > maxF) numFrames = maxF;
        for (CMItemCount i = 0; i < numFrames; i++) {
            float l = src[i * ch];
            float r = (ch >= 2) ? src[i * ch + 1] : l;
            if (l > 1.0f) l = 1.0f; else if (l < -1.0f) l = -1.0f;
            if (r > 1.0f) r = 1.0f; else if (r < -1.0f) r = -1.0f;
            tmp[outIdx++] = (int16_t)(l * 32767.0f);
            tmp[outIdx++] = (int16_t)(r * 32767.0f);
            if (outIdx >= 4094) {
                prism_audio_ring_push(tmp, outIdx);
                outIdx = 0;
            }
        }
    }

    if (outIdx > 0) {
        prism_audio_ring_push(tmp, outIdx);
    }
    if (blockBuf) CFRelease(blockBuf);
}

- (void)stream:(SCStream*)stream
didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer
        ofType:(SCStreamOutputType)type {
    (void)stream;
    if (@available(macOS 13.0, *)) {
        if (type == SCStreamOutputTypeAudio) {
            [self handleAudioSampleBuffer:sampleBuffer];
            return;
        }
    }
    if (type != SCStreamOutputTypeScreen) {
        return;
    }
    if (!CMSampleBufferIsValid(sampleBuffer)) {
        return;
    }
    CFArrayRef info = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, false);
    if (info && CFArrayGetCount(info) > 0) {
        NSDictionary* frame = (__bridge NSDictionary*)CFArrayGetValueAtIndex(info, 0);
        NSNumber* status = frame[SCStreamFrameInfoStatus];
        if (status && status.integerValue == SCFrameStatusIdle) return;
    }
    CVPixelBufferRef pb = CMSampleBufferGetImageBuffer(sampleBuffer);
    if (!pb || CVPixelBufferGetPixelFormatType(pb) != kCVPixelFormatType_32BGRA) return;

    // Retain only the newest surface. Copy it once, when the encoder is ready.
    CVPixelBufferRetain(pb);
    pthread_mutex_lock(&_lock);
    CVPixelBufferRef older = _latest;
    _latest = pb;
    _width = (uint32_t)CVPixelBufferGetWidth(pb);
    _height = (uint32_t)CVPixelBufferGetHeight(pb);
    _seq += 1;
    pthread_mutex_unlock(&_lock);
    if (older) CVPixelBufferRelease(older);
}

- (void)stream:(SCStream*)stream didStopWithError:(NSError*)error {
    (void)stream;
    (void)error;
    pthread_mutex_lock(&_lock);
    _stopped = 1;
    pthread_mutex_unlock(&_lock);
}

@end

// Use the same CoreGraphics ordering as enumerate_monitors(). ScreenCaptureKit
// may return displays in a different order, particularly after a hot-plug.
static CGDirectDisplayID prism_display_id(uint32_t index) {
    CGDirectDisplayID ids[8];
    uint32_t count = 0;
    if (CGGetActiveDisplayList(8, ids, &count) != kCGErrorSuccess || index >= count) {
        return kCGNullDirectDisplay;
    }
    return ids[index];
}

bool prism_display_bounds(uint32_t index, double* bounds) {
    CGDirectDisplayID display = prism_display_id(index);
    if (display == kCGNullDirectDisplay) return false;
    CGRect rect = CGDisplayBounds(display);
    if (CGRectIsEmpty(rect)) return false;
    bounds[0] = rect.origin.x;
    bounds[1] = rect.origin.y;
    bounds[2] = rect.size.width;
    bounds[3] = rect.size.height;
    return true;
}

void* prism_sck_start(
    uint32_t monitor_index,
    uint32_t* out_w,
    uint32_t* out_h,
    char* err_buf,
    size_t err_cap
) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            (void)CGMainDisplayID();
            bool preflight = CGPreflightScreenCaptureAccess();
            if (!preflight) {
                CGRequestScreenCaptureAccess();
            }

            dispatch_semaphore_t sem = dispatch_semaphore_create(0);
            __block SCShareableContent* foundContent = nil;
            __block NSError* contentErr = nil;

            void (^fetchBlock)(void) = ^{
                [SCShareableContent getShareableContentExcludingDesktopWindows:YES
                                                           onScreenWindowsOnly:YES
                                                             completionHandler:^(SCShareableContent* content, NSError* error) {
                    foundContent = content;
                    contentErr = error;
                    dispatch_semaphore_signal(sem);
                }];
            };
            if ([NSThread isMainThread]) {
                fetchBlock();
            } else {
                dispatch_async(dispatch_get_main_queue(), fetchBlock);
            }

            dispatch_time_t timeout = dispatch_time(DISPATCH_TIME_NOW, (int64_t)(15 * NSEC_PER_SEC));
            long waitRes = dispatch_semaphore_wait(sem, timeout);
            if (waitRes == 0 && preflight && !contentErr && foundContent && foundContent.displays.count == 0) {
                if (err_buf && err_cap) {
                    snprintf(err_buf, err_cap, "Mac 暂无可采集的屏幕，请确认屏幕已唤醒且 Mac 已解锁后重试");
                }
                return NULL;
            }
            if (waitRes != 0 || contentErr != nil || !foundContent || foundContent.displays.count == 0) {
                if (err_buf && err_cap > 0) {
                    snprintf(err_buf, err_cap, "preflight=%d wait=%ld displays=%lu err=%s",
                             preflight ? 1 : 0,
                             waitRes,
                             (unsigned long)(foundContent ? foundContent.displays.count : 0),
                             contentErr ? [[contentErr localizedDescription] UTF8String] : "none");
                }
                return NULL;
            }

            CGDirectDisplayID target = prism_display_id(monitor_index);
            SCDisplay* display = nil;
            for (SCDisplay* candidate in foundContent.displays) {
                if (candidate.displayID == target) {
                    display = candidate;
                    break;
                }
            }
            if (!display) {
                if (err_buf && err_cap) snprintf(err_buf, err_cap, "Display %u unavailable", monitor_index);
                return NULL;
            }
            // Native pixel dimensions also work for scaled Retina and 1x external screens.
            CGDisplayModeRef mode = CGDisplayCopyDisplayMode(target);
            double rawW = mode ? CGDisplayModeGetPixelWidth(mode) : display.width;
            double rawH = mode ? CGDisplayModeGetPixelHeight(mode) : display.height;
            if (mode) CGDisplayModeRelease(mode);
            if (rawW < 2 || rawH < 2) return NULL;
            if (rawW > 2560.0) {
                double scale = 2560.0 / rawW;
                rawW = 2560.0;
                rawH = rawH * scale;
            }
            uint32_t capW = (uint32_t)rawW;
            uint32_t capH = (uint32_t)rawH;
            capW = capW & ~1u;
            capH = capH & ~1u;

            SCContentFilter* filter = [[SCContentFilter alloc] initWithDisplay:display excludingWindows:@[]];
            SCStreamConfiguration* cfg = [[SCStreamConfiguration alloc] init];
            cfg.width = capW;
            cfg.height = capH;
            cfg.pixelFormat = kCVPixelFormatType_32BGRA;
            // The Rust scheduler limits consumption to the session's current cap.
            cfg.minimumFrameInterval = CMTimeMake(1, 144);
            // Hide host cursor from video so Windows client renders 0ms native local hardware cursor!
            cfg.showsCursor = NO;
            cfg.queueDepth = 3;

            int audio_enabled = 0;
            if (@available(macOS 13.0, *)) {
                cfg.capturesAudio = YES;
                cfg.excludesCurrentProcessAudio = YES;
                cfg.sampleRate = 48000;
                cfg.channelCount = 2;
                audio_enabled = 1;
            }

            prism_audio_ring_clear();

            PrismSckSession* session = [[PrismSckSession alloc] init];
            session->_width = capW;
            session->_height = capH;

            // Keep Mac display awake during active remote session (matches Windows SetThreadExecutionState!)
            IOPMAssertionID aid = 0;
            if (IOPMAssertionCreateWithName(
                    kIOPMAssertionTypePreventUserIdleDisplaySleep,
                    kIOPMAssertionLevelOn,
                    CFSTR("PrismDesk Active Remote Desktop Session"),
                    &aid) == kIOReturnSuccess) {
                session->_sleepAssertion = aid;
                session->_hasSleepAssertion = 1;
            }

            SCStream* stream = [[SCStream alloc] initWithFilter:filter configuration:cfg delegate:session];
            NSError* addErr = nil;
            if (![stream addStreamOutput:session type:SCStreamOutputTypeScreen sampleHandlerQueue:session->_videoQueue error:&addErr]) {
                if (err_buf && err_cap > 0) {
                    snprintf(err_buf, err_cap, "addStreamOutput err=%s",
                             addErr ? [[addErr localizedDescription] UTF8String] : "unknown");
                }
                if (session->_hasSleepAssertion) {
                    IOPMAssertionRelease(session->_sleepAssertion);
                    session->_hasSleepAssertion = 0;
                }
                return NULL;
            }
            if (audio_enabled) {
                if (@available(macOS 13.0, *)) {
                    NSError* audErr = nil;
                    [stream addStreamOutput:session type:SCStreamOutputTypeAudio sampleHandlerQueue:session->_audioQueue error:&audErr];
                }
            }
            session->_stream = stream;

            dispatch_semaphore_t startSem = dispatch_semaphore_create(0);
            __block NSError* startErr = nil;
            [stream startCaptureWithCompletionHandler:^(NSError* error) {
                startErr = error;
                dispatch_semaphore_signal(startSem);
            }];
            long startWait = dispatch_semaphore_wait(startSem, timeout);
            if (startWait != 0 || startErr != nil) {
                if (err_buf && err_cap > 0) {
                    snprintf(err_buf, err_cap, "startCapture wait=%ld err=%s",
                             startWait,
                             startErr ? [[startErr localizedDescription] UTF8String] : "unknown");
                }
                if (session->_hasSleepAssertion) {
                    IOPMAssertionRelease(session->_sleepAssertion);
                    session->_hasSleepAssertion = 0;
                }
                return NULL;
            }

            if (out_w) *out_w = capW;
            if (out_h) *out_h = capH;
            return (void*)CFBridgingRetain(session);
        }
        return NULL;
    }
}

int prism_sck_poll(
    void* handle,
    uint8_t* dst,
    size_t dst_cap,
    uint32_t* out_w,
    uint32_t* out_h,
    uint64_t* last_seq
) {
    if (!handle || !last_seq) return -1;
    PrismSckSession* session = (__bridge PrismSckSession*)handle;
    pthread_mutex_lock(&session->_lock);
    if (session->_stopped) {
        pthread_mutex_unlock(&session->_lock);
        return -2;
    }
    if (session->_seq == *last_seq || !session->_latest || session->_width == 0 || session->_height == 0) {
        pthread_mutex_unlock(&session->_lock);
        return 0;
    }
    size_t needed = (size_t)session->_width * (size_t)session->_height * 4;
    if (out_w) *out_w = session->_width;
    if (out_h) *out_h = session->_height;
    if (dst_cap < needed || !dst) {
        pthread_mutex_unlock(&session->_lock);
        return -1;
    }
    CVPixelBufferRef pb = session->_latest;
    session->_latest = NULL;
    *last_seq = session->_seq;
    pthread_mutex_unlock(&session->_lock);

    if (CVPixelBufferLockBaseAddress(pb, kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess) {
        CVPixelBufferRelease(pb);
        return 0;
    }
    const uint8_t* src = (const uint8_t*)CVPixelBufferGetBaseAddress(pb);
    size_t stride = CVPixelBufferGetBytesPerRow(pb);
    size_t rowBytes = CVPixelBufferGetWidth(pb) * 4;
    size_t height = CVPixelBufferGetHeight(pb);
    bool valid = src && stride >= rowBytes && rowBytes * height == needed;
    if (valid && stride == rowBytes) {
        memcpy(dst, src, needed);
    } else if (valid) {
        for (size_t y = 0; y < height; y++) {
            memcpy(dst + y * rowBytes, src + y * stride, rowBytes);
        }
    }
    CVPixelBufferUnlockBaseAddress(pb, kCVPixelBufferLock_ReadOnly);
    CVPixelBufferRelease(pb);
    return valid ? 1 : 0;
}

void prism_sck_stop(void* handle) {
    if (!handle) return;
    @autoreleasepool {
        PrismSckSession* session = (PrismSckSession*)CFBridgingRelease(handle);
        if (session->_hasSleepAssertion) {
            IOPMAssertionRelease(session->_sleepAssertion);
            session->_hasSleepAssertion = 0;
        }
        if (session->_stream) {
            dispatch_semaphore_t sem = dispatch_semaphore_create(0);
            [session->_stream stopCaptureWithCompletionHandler:^(NSError* error) {
                (void)error;
                dispatch_semaphore_signal(sem);
            }];
            dispatch_time_t timeout = dispatch_time(DISPATCH_TIME_NOW, (int64_t)(2 * NSEC_PER_SEC));
            dispatch_semaphore_wait(sem, timeout);
            session->_stream = nil;
        }
        prism_audio_ring_clear();
    }
}

/// Detect current macOS system cursor shape for 0ms client-side local hardware cursor rendering.
/// Codes match prism_proto::CursorShapeKind (0=Default, 1=Pointer, 2=Text, 3=Crosshair, 5=ResizeNs, 6=ResizeEw, 11=NotAllowed).
int prism_mac_cursor_shape(void) {
    @autoreleasepool {
        NSCursor* cur = [NSCursor currentSystemCursor];
        if (!cur) return 0;
        if ([cur isEqual:[NSCursor IBeamCursor]]) return 2;
        if ([cur isEqual:[NSCursor pointingHandCursor]]) return 1;
        if ([cur isEqual:[NSCursor crosshairCursor]]) return 3;
        if ([cur isEqual:[NSCursor resizeUpDownCursor]] || [cur isEqual:[NSCursor resizeUpCursor]] || [cur isEqual:[NSCursor resizeDownCursor]]) return 5;
        if ([cur isEqual:[NSCursor resizeLeftRightCursor]] || [cur isEqual:[NSCursor resizeLeftCursor]] || [cur isEqual:[NSCursor resizeRightCursor]]) return 6;
        if ([cur isEqual:[NSCursor operationNotAllowedCursor]]) return 11;
        return 0;
    }
}
