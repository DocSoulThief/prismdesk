#import <Foundation/Foundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <pthread.h>
#import <stdint.h>
#import <unistd.h>

// macOS CoreGraphics CGVirtualDisplay API (available macOS 11+, Apple Silicon & Intel).
// Used by BetterDisplay, DeskPad, and native remote display hosts to create exact-resolution
// 16:9 high-refresh virtual displays without notch or letterboxing.
@interface CGVirtualDisplayMode : NSObject
@property(readonly, nonatomic) unsigned int width;
@property(readonly, nonatomic) unsigned int height;
@property(readonly, nonatomic) double refreshRate;
- (instancetype)initWithWidth:(unsigned int)width
                       height:(unsigned int)height
                  refreshRate:(double)refreshRate;
@end

@interface CGVirtualDisplaySettings : NSObject
@property(nonatomic) unsigned int hiDPI;
@property(retain, nonatomic) NSArray<CGVirtualDisplayMode*>* modes;
@end

@interface CGVirtualDisplayDescriptor : NSObject
@property(retain, nonatomic) dispatch_queue_t queue;
@property(retain, nonatomic) NSString* name;
@property(nonatomic) unsigned int maxPixelsWide;
@property(nonatomic) unsigned int maxPixelsHigh;
@property(nonatomic) CGSize sizeInMillimeters;
@property(nonatomic) unsigned int productID;
@property(nonatomic) unsigned int vendorID;
@property(nonatomic) unsigned int serialNum;
@property(nonatomic) CGPoint whitePoint;
@property(nonatomic) CGPoint redPrimary;
@property(nonatomic) CGPoint greenPrimary;
@property(nonatomic) CGPoint bluePrimary;
@property(copy, nonatomic) void (^terminationHandler)(id, id);
@end

@interface CGVirtualDisplay : NSObject
@property(readonly, nonatomic) CGDirectDisplayID displayID;
- (instancetype)initWithDescriptor:(CGVirtualDisplayDescriptor*)descriptor;
- (BOOL)applySettings:(CGVirtualDisplaySettings*)settings;
@end

static pthread_mutex_t g_vdisp_lock = PTHREAD_MUTEX_INITIALIZER;
static CGVirtualDisplay* g_vdisplay = nil;
static CGDirectDisplayID g_vdisplay_id = kCGNullDirectDisplay;
static uint32_t g_vdisplay_w = 0;
static uint32_t g_vdisplay_h = 0;
static uint32_t g_vdisplay_hz = 0;

static int32_t find_display_index(CGDirectDisplayID target) {
    if (target == kCGNullDirectDisplay) return -1;
    CGDirectDisplayID ids[16];
    uint32_t count = 0;
    if (CGGetActiveDisplayList(16, ids, &count) != kCGErrorSuccess) {
        return -1;
    }
    for (uint32_t i = 0; i < count; i++) {
        if (ids[i] == target) {
            return (int32_t)i;
        }
    }
    return -1;
}

static void promote_vdisplay_to_primary(CGDirectDisplayID vdisp, uint32_t width) {
    CGDirectDisplayID ids[16];
    uint32_t count = 0;
    if (CGGetActiveDisplayList(16, ids, &count) != kCGErrorSuccess || count == 0) {
        return;
    }
    CGDisplayConfigRef cfg = NULL;
    if (CGBeginDisplayConfiguration(&cfg) != kCGErrorSuccess || !cfg) {
        return;
    }
    // Put virtual display at (0, 0) so macOS Menu Bar, Dock, and new windows open directly
    // on the 16:9 2K remote monitor with zero black bars or notch.
    CGConfigureDisplayOrigin(cfg, vdisp, 0, 0);
    int32_t next_x = (int32_t)width;
    for (uint32_t i = 0; i < count; i++) {
        if (ids[i] == vdisp) continue;
        CGConfigureDisplayOrigin(cfg, ids[i], next_x, 0);
        size_t pw = CGDisplayPixelsWide(ids[i]);
        next_x += (int32_t)(pw > 0 ? pw : 1920);
    }
    CGCompleteDisplayConfiguration(cfg, kCGConfigureForSession);
}

void prism_mac_vdisplay_destroy(void) {
    @autoreleasepool {
        pthread_mutex_lock(&g_vdisp_lock);
        g_vdisplay = nil;
        g_vdisplay_id = kCGNullDirectDisplay;
        g_vdisplay_w = 0;
        g_vdisplay_h = 0;
        g_vdisplay_hz = 0;
        pthread_mutex_unlock(&g_vdisp_lock);
    }
}

uint32_t prism_mac_vdisplay_id(void) {
    pthread_mutex_lock(&g_vdisp_lock);
    uint32_t id = (uint32_t)g_vdisplay_id;
    pthread_mutex_unlock(&g_vdisp_lock);
    return id;
}

int32_t prism_mac_vdisplay_index(void) {
    pthread_mutex_lock(&g_vdisp_lock);
    CGDirectDisplayID id = g_vdisplay_id;
    pthread_mutex_unlock(&g_vdisp_lock);
    return find_display_index(id);
}

// Create or reconfigure a native macOS CGVirtualDisplay at exact width x height @ refresh_hz.
// Returns the 0-based monitor index in CGGetActiveDisplayList, or -1 on failure.
int32_t prism_mac_vdisplay_create(
    uint32_t width,
    uint32_t height,
    uint32_t refresh_hz,
    uint32_t* out_display_id
) {
    @autoreleasepool {
        if (width < 640 || height < 480) return -1;
        if (refresh_hz < 30 || refresh_hz > 240) refresh_hz = 60;

        Class descCls = NSClassFromString(@"CGVirtualDisplayDescriptor");
        Class dispCls = NSClassFromString(@"CGVirtualDisplay");
        Class settCls = NSClassFromString(@"CGVirtualDisplaySettings");
        Class modeCls = NSClassFromString(@"CGVirtualDisplayMode");
        if (!descCls || !dispCls || !settCls || !modeCls) {
            return -1;
        }

        pthread_mutex_lock(&g_vdisp_lock);

        // Reuse existing virtual display if already matching requested dimensions & refresh
        if (g_vdisplay != nil && g_vdisplay_id != kCGNullDirectDisplay &&
            g_vdisplay_w == width && g_vdisplay_h == height && g_vdisplay_hz == refresh_hz) {
            int32_t idx = find_display_index(g_vdisplay_id);
            if (idx >= 0) {
                if (out_display_id) *out_display_id = (uint32_t)g_vdisplay_id;
                pthread_mutex_unlock(&g_vdisp_lock);
                return idx;
            }
        }

        // Tear down any previous virtual display before creating the new mode
        g_vdisplay = nil;
        g_vdisplay_id = kCGNullDirectDisplay;
        g_vdisplay_w = 0;
        g_vdisplay_h = 0;
        g_vdisplay_hz = 0;

        CGVirtualDisplayDescriptor* desc = [[descCls alloc] init];
        desc.queue = dispatch_queue_create("com.prismdesk.vdisplay", DISPATCH_QUEUE_SERIAL);
        desc.name = [NSString stringWithFormat:@"PrismDesk %ux%u", width, height];
        desc.maxPixelsWide = width;
        desc.maxPixelsHigh = height;
        // 27-inch physical width (~597mm) with exact aspect ratio so macOS DPI looks crisp
        double physW = 597.0;
        double physH = physW * ((double)height / (double)width);
        desc.sizeInMillimeters = CGSizeMake(physW, physH);
        desc.vendorID = 0x1E6D;
        desc.productID = 0x5B11;
        desc.serialNum = 0x20261222;
        desc.redPrimary = CGPointMake(0.6400, 0.3300);
        desc.greenPrimary = CGPointMake(0.3000, 0.6000);
        desc.bluePrimary = CGPointMake(0.1500, 0.0600);
        desc.whitePoint = CGPointMake(0.3127, 0.3290);

        CGVirtualDisplay* vdisp = [[dispCls alloc] initWithDescriptor:desc];
        if (!vdisp || vdisp.displayID == kCGNullDirectDisplay) {
            pthread_mutex_unlock(&g_vdisp_lock);
            return -1;
        }

        CGVirtualDisplaySettings* settings = [[settCls alloc] init];
        settings.hiDPI = 0;
        NSMutableArray* modes = [NSMutableArray array];
        [modes addObject:[[modeCls alloc] initWithWidth:width height:height refreshRate:(double)refresh_hz]];
        if (refresh_hz != 60) {
            [modes addObject:[[modeCls alloc] initWithWidth:width height:height refreshRate:60.0]];
        }
        settings.modes = modes;
        if (![vdisp applySettings:settings]) {
            pthread_mutex_unlock(&g_vdisp_lock);
            return -1;
        }

        CGDirectDisplayID did = vdisp.displayID;
        g_vdisplay = vdisp;
        g_vdisplay_id = did;
        g_vdisplay_w = width;
        g_vdisplay_h = height;
        g_vdisplay_hz = refresh_hz;
        pthread_mutex_unlock(&g_vdisp_lock);

        // Wait for WindowServer to register the virtual display in CGGetActiveDisplayList
        int32_t idx = -1;
        for (int attempt = 0; attempt < 40; attempt++) {
            idx = find_display_index(did);
            if (idx >= 0) break;
            usleep(50000); // 50ms
        }
        if (idx < 0) {
            prism_mac_vdisplay_destroy();
            return -1;
        }

        // Promote virtual display to primary (0, 0) and give WindowServer a brief settle
        promote_vdisplay_to_primary(did, width);
        usleep(180000); // 180ms settle for ScreenCaptureKit display list
        idx = find_display_index(did);
        if (idx < 0) {
            prism_mac_vdisplay_destroy();
            return -1;
        }

        if (out_display_id) *out_display_id = (uint32_t)did;
        return idx;
    }
}
