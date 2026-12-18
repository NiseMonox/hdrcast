// An mpv C plugin (docs/design.md §3.1), loaded into HdrCast's player with --script: full screen without the
// menu bar and the Dock.
//
// mpv 0.41's own full screen on macOS (--native-fs=no) auto-hides them (NSApp.presentationOptions =
// [.autoHideMenuBar, .autoHideDock] in video/out/mac/window.swift, no option to change it), so the menu bar slides
// in whenever the pointer touches the top edge of the screen and the Dock at the bottom: under remote control those
// edges are the host's title bars and taskbar. This turns mpv's choice into the hidden kind (as SDL's full screen
// does): while mpv is the active app there is no menu bar and no Dock at all; Cmd+Tab still switches apps, and the
// system shows both again for the app that comes to the front. Leaving full screen, mpv sets [] itself.
#import <AppKit/AppKit.h>

static const NSApplicationPresentationOptions auto_hide =
    NSApplicationPresentationAutoHideMenuBar | NSApplicationPresentationAutoHideDock;
static const NSApplicationPresentationOptions hide =
    NSApplicationPresentationHideMenuBar | NSApplicationPresentationHideDock;

// Main thread only. Only mpv's exact full-screen value is replaced: hiding the menu bar needs the Dock hidden too,
// and AppKit throws on a combination it does not allow, which would end the player.
static void hide_menu_bar(void) {
    if (NSApp.presentationOptions == auto_hide)
        NSApp.presentationOptions = hide;
}

static void hide_menu_bar_soon(void) {
    dispatch_async(dispatch_get_main_queue(), ^{
        hide_menu_bar();
    });
}

// Called by mpv on the plugin's own thread; returning ends the plugin's thread, not what it set up.
__attribute__((visibility("default"))) int mpv_open_cplugin(void *handle) {
    (void)handle;
    // mpv goes full screen on the main thread: it sets the options, then grows the window to the screen, so a resize
    // is when to look (afterwards, once mpv is done); once now as well, in case it was full screen before this ran.
    [NSNotificationCenter.defaultCenter addObserverForName:NSWindowDidResizeNotification
                                                    object:nil
                                                     queue:nil
                                                usingBlock:^(NSNotification *note) {
                                                    (void)note;
                                                    hide_menu_bar_soon();
                                                }];
    hide_menu_bar_soon();
    return 0;
}
