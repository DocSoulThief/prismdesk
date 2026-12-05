#import <Foundation/Foundation.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <CoreGraphics/CoreGraphics.h>
#import <pthread.h>
#import <stdint.h>
#import <stdlib.h>
#import <string.h>

@interface PrismSckSession : NSObject <SCStreamOutput, SCStreamDelegate> {
@public
    SCStream* _stream;
    dispatch_queue_t _queue;
    pthread_mutex_t _lock;
    uint8_t* _buf;
    size_t _bufCap;
    uint32_t _width;
    uint32_t _height;
    uint64_t _seq;
    int _stopped;
}
@end

@implementation PrismSckSession

- (instancetype)init {
    self = [super init];
    if (self) {
        pthread_mutex_init(&_lock, NULL);
        _buf = NULL;
        _bufCap = 0;
        _width = 0;
        _height = 0;
        _seq = 0;
        _stopped = 0;
        _queue = dispatch_queue_create("com.prismdesk.sck.capture", DISPATCH_QUEUE_SERIAL);
    }
    return self;
}

- (void)dealloc {
    pthread_mutex_lock(&_lock);
    if (_buf) {
        free(_buf);
        _buf = NULL;
    }
    _bufCap = 0;
    pthread_mutex_unlock(&_lock);
    pthread_mutex_destroy(&_lock);
}

- (void)stream:(SCStream*)stream
didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer
        ofType:(SCStreamOutputType)type {
    (void)stream;
    if (type != SCStreamOutputTypeScreen) {
        return;
    }
    if (!CMSampleBufferIsValid(sampleBuffer)) {
        return;
    }
    CVImageBufferRef pb = CMSampleBufferGetImageBuffer(sampleBuffer);
    if (!pb) {
        return;
    }
    if (CVPixelBufferLockBaseAddress(pb, kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess) {
        return;
    }
    size_t w = CVPixelBufferGetWidth(pb);
    size_t h = CVPixelBufferGetHeight(pb);
    size_t bpr = CVPixelBufferGetBytesPerRow(pb);
    const uint8_t* src = (const uint8_t*)CVPixelBufferGetBaseAddress(pb);
    if (src && w > 0 && h > 0) {
        size_t rowBytes = w * 4;
        size_t total = rowBytes * h;
        pthread_mutex_lock(&_lock);
        if (total > _bufCap) {
            uint8_t* next = (uint8_t*)realloc(_buf, total);
            if (next) {
                _buf = next;
                _bufCap = total;
            }
        }
        if (_buf && _bufCap >= total) {
            if (bpr == rowBytes) {
                memcpy(_buf, src, total);
            } else {
                for (size_t y = 0; y < h; y++) {
                    memcpy(_buf + y * rowBytes, src + y * bpr, rowBytes);
                }
            }
            _width = (uint32_t)w;
            _height = (uint32_t)h;
            _seq += 1;
        }
        pthread_mutex_unlock(&_lock);
    }
    CVPixelBufferUnlockBaseAddress(pb, kCVPixelBufferLock_ReadOnly);
}

- (void)stream:(SCStream*)stream didStopWithError:(NSError*)error {
    (void)stream;
    (void)error;
    pthread_mutex_lock(&_lock);
    _stopped = 1;
    pthread_mutex_unlock(&_lock);
}

@end

void* prism_sck_start(
    uint32_t monitor_index,
    uint32_t* out_w,
    uint32_t* out_h,
    char* err_buf,
    size_t err_cap
) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            // Ensure WindowServer connection is active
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

            NSUInteger idx = (monitor_index < foundContent.displays.count) ? monitor_index : 0;
            SCDisplay* display = foundContent.displays[idx];
            // Capture at crisp Retina HiDPI (2x logical, smoothly capped at 2560px wide for 60fps HEVC)
            double rawW = (double)display.width * 2.0;
            double rawH = (double)display.height * 2.0;
            if (rawW > 2560.0) {
                double scale = 2560.0 / rawW;
                rawW = 2560.0;
                rawH = rawH * scale;
            }
            uint32_t capW = (uint32_t)rawW;
            uint32_t capH = (uint32_t)rawH;
            if (capW < 640) capW = 640;
            if (capH < 480) capH = 480;
            // Ensure even dimensions for hardware HEVC encoders
            capW = capW & ~1u;
            capH = capH & ~1u;

            SCContentFilter* filter = [[SCContentFilter alloc] initWithDisplay:display excludingWindows:@[]];
            SCStreamConfiguration* cfg = [[SCStreamConfiguration alloc] init];
            cfg.width = capW;
            cfg.height = capH;
            cfg.pixelFormat = kCVPixelFormatType_32BGRA;
            cfg.minimumFrameInterval = CMTimeMake(1, 60);
            cfg.showsCursor = YES;
            cfg.queueDepth = 3;

            PrismSckSession* session = [[PrismSckSession alloc] init];
            session->_width = capW;
            session->_height = capH;

            SCStream* stream = [[SCStream alloc] initWithFilter:filter configuration:cfg delegate:session];
            NSError* addErr = nil;
            if (![stream addStreamOutput:session type:SCStreamOutputTypeScreen sampleHandlerQueue:session->_queue error:&addErr]) {
                if (err_buf && err_cap > 0) {
                    snprintf(err_buf, err_cap, "addStreamOutput err=%s",
                             addErr ? [[addErr localizedDescription] UTF8String] : "unknown");
                }
                return NULL;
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
    if (session->_seq == *last_seq || !session->_buf || session->_width == 0 || session->_height == 0) {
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
    memcpy(dst, session->_buf, needed);
    *last_seq = session->_seq;
    pthread_mutex_unlock(&session->_lock);
    return 1;
}

void prism_sck_stop(void* handle) {
    if (!handle) return;
    @autoreleasepool {
        PrismSckSession* session = (PrismSckSession*)CFBridgingRelease(handle);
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
    }
}
