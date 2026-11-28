#include "appwindow.h"

#include <SDL_syswm.h>
#import <AppKit/AppKit.h>
#include <exception>

namespace {

NSWindow* nsWindowFor(SDL_Window* window)
{
    if (!window) {
        return nil;
    }
    SDL_SysWMinfo info;
    SDL_VERSION(&info.version);
    if (!SDL_GetWindowWMInfo(window, &info) || info.subsystem != SDL_SYSWM_COCOA) {
        return nil;
    }
    return info.info.cocoa.window;
}

}

namespace AppWindow {

void setAppIcon(const QByteArray& png)
{
    if (png.isEmpty()) {
        return;
    }
    NSData* data = [NSData dataWithBytes:png.constData() length:(NSUInteger)png.size()];
    NSImage* image = [[NSImage alloc] initWithData:data];
    if (image) {
        [NSApp setApplicationIconImage:image];
    }
}

void beginDesk(SDL_Window* keyWindow, const QRect& screenPts, double pointsPerHostPx, int deskW, int deskH,
               const DeskwmCallbacks& callbacks)
{
    NSWindow* ns = nsWindowFor(keyWindow);
    if (!ns) {
        return;
    }
    setDeskActive(true);
    deskwm_begin((__bridge void*)ns, screenPts.x(), screenPts.y(), screenPts.width(), screenPts.height(),
                 pointsPerHostPx, deskW, deskH, callbacks);
}

void closeChildren()
{
    deskwm_end();
}

void* watchTrackpad(SDL_Window* window, bool (*active)(void* ctx), void* ctx)
{
    NSWindow* ns = nsWindowFor(window);
    return ns ? deskwm_trackpad_watch((__bridge void*)ns, active, ctx) : nullptr;
}

void unwatchTrackpad(void* watch)
{
    deskwm_trackpad_unwatch(watch);
}

void* showConnecting(SDL_Window* window)
{
    NSView* content = nsWindowFor(window).contentView;
    if (!content) {
        return nullptr;
    }
    NSView* placeholder = [[NSView alloc] initWithFrame:content.bounds];
    placeholder.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;
    placeholder.wantsLayer = YES;
    placeholder.layer.backgroundColor = [NSColor colorWithWhite:0 alpha:0.5].CGColor;

    NSProgressIndicator* spinner = [[NSProgressIndicator alloc] init];
    spinner.style = NSProgressIndicatorStyleSpinning;
    spinner.appearance = [NSAppearance appearanceNamed:NSAppearanceNameDarkAqua];
    [spinner startAnimation:nil];
    NSTextField* label = [NSTextField labelWithString:@"Connecting…"];
    label.font = [NSFont systemFontOfSize:20 weight:NSFontWeightMedium];
    label.textColor = NSColor.whiteColor;
    NSStackView* stack = [NSStackView stackViewWithViews:@[spinner, label]];
    [spinner release];
    stack.orientation = NSUserInterfaceLayoutOrientationVertical;
    stack.spacing = 12;
    stack.translatesAutoresizingMaskIntoConstraints = NO;
    [placeholder addSubview:stack];
    [NSLayoutConstraint activateConstraints:@[
        [stack.centerXAnchor constraintEqualToAnchor:placeholder.centerXAnchor],
        [stack.centerYAnchor constraintEqualToAnchor:placeholder.centerYAnchor],
    ]];

    [content addSubview:placeholder positioned:NSWindowAbove relativeTo:nil];
    return (__bridge void*)placeholder;
}

void hideConnecting(void* placeholder)
{
    if (!placeholder) {
        return;
    }
    NSView* view = (__bridge NSView*)placeholder;
    [view removeFromSuperview];
    [view release];
}

QString describeCurrentException()
{
    @try {
        throw;
    }
    @catch (NSException* e) {
        NSArray<NSString*>* stack = e.callStackSymbols;
        NSRange keep = NSMakeRange(0, MIN((NSUInteger)10, stack.count));
        return QString::fromNSString([NSString stringWithFormat:@"%@: %@\n  %@", e.name, e.reason,
                                      [[stack subarrayWithRange:keep] componentsJoinedByString:@"\n  "]]);
    }
    @catch (...) {
    }
    return QStringLiteral("(not an AppKit exception)");
}

}
