#import <Cocoa/Cocoa.h>

typedef void (*PrismTrayCallback)(void);

static PrismTrayCallback g_on_show = NULL;
static PrismTrayCallback g_on_exit = NULL;

@interface PrismMacTrayHandler : NSObject
- (void)onShow:(id)sender;
- (void)onExit:(id)sender;
@end

@implementation PrismMacTrayHandler
- (void)onShow:(id)sender {
    (void)sender;
    [NSApp activateIgnoringOtherApps:YES];
    if (g_on_show) g_on_show();
}
- (void)onExit:(id)sender {
    (void)sender;
    if (g_on_exit) g_on_exit();
}
@end

static NSStatusItem* g_status_item = nil;
static PrismMacTrayHandler* g_tray_handler = nil;

static NSImage* create_prism_template_icon(void) {
    NSSize sz = NSMakeSize(18.0, 18.0);
    NSImage* img = [NSImage imageWithSize:sz flipped:NO drawingHandler:^BOOL(NSRect dstRect) {
        (void)dstRect;
        NSBezierPath* tri = [NSBezierPath bezierPath];
        [tri moveToPoint:NSMakePoint(9.0, 16.0)];
        [tri lineToPoint:NSMakePoint(2.2, 3.0)];
        [tri lineToPoint:NSMakePoint(15.8, 3.0)];
        [tri closePath];
        [tri setLineWidth:1.6];
        [[NSColor blackColor] setStroke];
        [tri stroke];

        NSBezierPath* ridge = [NSBezierPath bezierPath];
        [ridge moveToPoint:NSMakePoint(9.0, 15.5)];
        [ridge lineToPoint:NSMakePoint(9.0, 3.2)];
        [ridge setLineWidth:1.3];
        [ridge stroke];
        return YES;
    }];
    [img setTemplate:YES];
    return img;
}

void prism_mac_tray_init(PrismTrayCallback on_show, PrismTrayCallback on_exit) {
    g_on_show = on_show;
    g_on_exit = on_exit;
    dispatch_async(dispatch_get_main_queue(), ^{
        if (g_status_item != nil) return;
        g_tray_handler = [[PrismMacTrayHandler alloc] init];
        g_status_item = [[NSStatusBar systemStatusBar] statusItemWithLength:NSSquareStatusItemLength];
        NSStatusBarButton* btn = g_status_item.button;
        if (btn) {
            btn.image = create_prism_template_icon();
            btn.toolTip = @"PrismDesk 远程桌面 (运行中)";
        }
        NSMenu* menu = [[NSMenu alloc] initWithTitle:@"PrismDesk"];
        NSMenuItem* showItem = [[NSMenuItem alloc] initWithTitle:@"显示 PrismDesk 主窗口"
                                                          action:@selector(onShow:)
                                                   keyEquivalent:@""];
        showItem.target = g_tray_handler;
        [menu addItem:showItem];
        [menu addItem:[NSMenuItem separatorItem]];
        NSMenuItem* exitItem = [[NSMenuItem alloc] initWithTitle:@"退出 PrismDesk"
                                                          action:@selector(onExit:)
                                                   keyEquivalent:@"q"];
        exitItem.target = g_tray_handler;
        [menu addItem:exitItem];
        g_status_item.menu = menu;
    });
}

void prism_mac_activate_app(void) {
    dispatch_async(dispatch_get_main_queue(), ^{
        [NSApp activateIgnoringOtherApps:YES];
    });
}
