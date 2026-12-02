#import <AppKit/AppKit.h>
#import <Carbon/Carbon.h>
#import <InputMethodKit/InputMethodKit.h>
#import <IOKit/hidsystem/IOLLEvent.h>
#import <dispatch/dispatch.h>

#include <stdlib.h>
#include <stdio.h>
#include <string.h>

#include "bridge.h"
#include "candidate_panel.h"
#ifdef SWEET_MAVERICKS
#include "settings_window.h"
#endif

static NSRange NoReplacement(void) {
    return NSMakeRange(NSNotFound, 0);
}

static NSDictionary *Snapshot(SweetContext *context) {
    const char *snapshot = sweet_macos_snapshot(context);
    if (!snapshot) return nil;
    NSData *data = [NSData dataWithBytesNoCopy:(void *)snapshot length:strlen(snapshot) freeWhenDone:NO];
    return [NSJSONSerialization JSONObjectWithData:data options:0 error:NULL];
}

// The shared keymap uses Windows virtual keys. Use the keyboard layout's
// unshifted characters for letters and symbols, and Carbon codes for editing keys.
static uint16_t VirtualKey(NSEvent *event) {
    switch (event.keyCode) {
        case kVK_Return: case kVK_ANSI_KeypadEnter: return 0x0D;
        case kVK_Tab: return 0x09;
        case kVK_Space: return 0x20;
        case kVK_Delete: return 0x08;
        case kVK_ForwardDelete: return 0x2E;
        case kVK_Escape: return 0x1B;
        case kVK_LeftArrow: return 0x25;
        case kVK_UpArrow: return 0x26;
        case kVK_RightArrow: return 0x27;
        case kVK_DownArrow: return 0x28;
        case kVK_Home: return 0x24;
        case kVK_End: return 0x23;
        case kVK_PageUp: return 0x21;
        case kVK_PageDown: return 0x22;
        case kVK_F1: return 0x70;
        case kVK_F2: return 0x71;
        case kVK_F3: return 0x72;
        case kVK_F4: return 0x73;
        case kVK_F5: return 0x74;
        case kVK_F6: return 0x75;
        case kVK_F7: return 0x76;
        case kVK_F8: return 0x77;
        case kVK_F9: return 0x78;
        case kVK_F10: return 0x79;
        case kVK_F11: return 0x7A;
        case kVK_F12: return 0x7B;
        case kVK_JIS_Eisu: return 0xF0;
        case kVK_JIS_Kana: return 0xF2;
    }
    NSString *unshifted;
    if ((event.modifierFlags & (NSEventModifierFlagShift | NSEventModifierFlagControl | NSEventModifierFlagOption)) == 0) {
        unshifted = event.characters;
    } else {
        // Before 10.15, Shift still applies to these characters.
        unshifted = event.charactersIgnoringModifiers;
#ifndef SWEET_MAVERICKS
        if (@available(macOS 10.15, *)) unshifted = [event charactersByApplyingModifiers:0];
#endif
    }
    if (unshifted.length != 1) return 0;
    unichar ch = [unshifted characterAtIndex:0];
    if (ch >= 'a' && ch <= 'z') ch -= 32;
    if ((ch >= 'A' && ch <= 'Z') || (ch >= '0' && ch <= '9')) return ch;
    switch (ch) {
        case ';': return 0xBA;
        case '=': return 0xBB;
        case ',': return 0xBC;
        case '-': return 0xBD;
        case '.': return 0xBE;
        case '/': return 0xBF;
        case '`': return 0xC0;
        case '[': return 0xDB;
        case '\\': return 0xDC;
        case ']': return 0xDD;
        case '\'': return 0xDE;
        default: return 0;
    }
}

static BOOL HandleModifier(SweetContext *context, NSEvent *event) {
    uint16_t vk;
    NSUInteger side;
    NSUInteger family;
    switch (event.keyCode) {
        case kVK_Shift:        vk = 0xA0; side = NX_DEVICELSHIFTKEYMASK; family = NSEventModifierFlagShift; break;
        case kVK_RightShift:   vk = 0xA1; side = NX_DEVICERSHIFTKEYMASK; family = NSEventModifierFlagShift; break;
        case kVK_Control:      vk = 0xA2; side = NX_DEVICELCTLKEYMASK; family = NSEventModifierFlagControl; break;
        case kVK_RightControl: vk = 0xA3; side = NX_DEVICERCTLKEYMASK; family = NSEventModifierFlagControl; break;
        case kVK_Option:       vk = 0xA4; side = NX_DEVICELALTKEYMASK; family = NSEventModifierFlagOption; break;
        case kVK_RightOption:  vk = 0xA5; side = NX_DEVICERALTKEYMASK; family = NSEventModifierFlagOption; break;
        default: return sweet_macos_modifier(context, 0, true, false);
    }
    const NSUInteger modifiers = NSEventModifierFlagShift | NSEventModifierFlagControl |
        NSEventModifierFlagOption | NSEventModifierFlagCommand | NSEventModifierFlagFunction;
    const NSUInteger sides = NX_DEVICELSHIFTKEYMASK | NX_DEVICERSHIFTKEYMASK |
        NX_DEVICELCTLKEYMASK | NX_DEVICERCTLKEYMASK | NX_DEVICELALTKEYMASK | NX_DEVICERALTKEYMASK;
    const NSUInteger flags = event.modifierFlags;
    const BOOL alone = (flags & modifiers & ~family) == 0 && (flags & sides & ~side) == 0;
    return sweet_macos_modifier(context, vk, (flags & side) != 0, alone);
}

@interface SweetInputController : IMKInputController
- (void)selectCandidateRow:(NSUInteger)row;
- (void)applyLiveUpdate;
@end

@interface SweetNotifyToken : NSObject
@property(nonatomic, weak) SweetInputController *controller;
@end

@implementation SweetNotifyToken
@end

static void OnLiveReady(void *user) {
    SweetNotifyToken *token = (__bridge SweetNotifyToken *)user;
    dispatch_async(dispatch_get_main_queue(), ^{
        [token.controller applyLiveUpdate];
    });
}

@implementation SweetInputController {
    SweetContext *_context;
    SweetCandidatePanel *_panel;
    void *_notifyToken;
    BOOL _marked;
    NSString *_lastPreedit;
    NSArray *_lastSpans;
    NSUInteger _lastCaret;
    NSUInteger _lastAnchorIndex;
    NSRect _lastAnchorRect;
    BOOL _hasLastAnchor;
}

- (instancetype)initWithServer:(IMKServer *)server delegate:(id)delegate client:(id)client {
    self = [super initWithServer:server delegate:delegate client:client];
    if (self) {
        _context = sweet_macos_new();
        if (_context) {
            SweetNotifyToken *token = [[SweetNotifyToken alloc] init];
            token.controller = self;
            _notifyToken = (__bridge_retained void *)token;
            sweet_macos_set_notify(_context, OnLiveReady, _notifyToken);
        }
    }
    return self;
}

- (void)dealloc {
    [_panel hide];
    if (_context) {
        sweet_macos_set_notify(_context, NULL, NULL);
        sweet_macos_free(_context);
    }
    if (_notifyToken) {
        CFRelease(_notifyToken);
        _notifyToken = NULL;
    }
}

- (NSUInteger)recognizedEvents:(id)sender {
    return NSEventMaskKeyDown | NSEventMaskFlagsChanged;
}

- (void)activateServer:(id)sender {
    [super activateServer:sender];
    if (_context) sweet_macos_activate(_context);
}

- (void)deactivateServer:(id)sender {
    if (_marked || _panel.visible) {
        [self commitComposition:sender];
    }
    _hasLastAnchor = NO;
    _lastPreedit = nil;
    _lastSpans = nil;
    [super deactivateServer:sender];
}

- (void)discardComposition {
    sweet_macos_finish(_context, false);
    [_panel hide];
    _marked = NO;
    _hasLastAnchor = NO;
    _lastPreedit = nil;
    _lastSpans = nil;
}

- (void)commitComposition:(id)sender {
    if (!_context) return;
    if (IsSecureEventInputEnabled()) {
        [self discardComposition];
        return;
    }
    sweet_macos_finish(_context, true);
    [self publishToClient:sender];
}

- (BOOL)handleEvent:(NSEvent *)event client:(id)sender {
    if (!_context) return NO;
    if (IsSecureEventInputEnabled()) {
        [self discardComposition];
        return NO;
    }
    if (event.type == NSEventTypeFlagsChanged) {
        if (HandleModifier(_context, event)) {
            [self publishToClient:sender];
        }
        return NO;
    }
    if (event.type != NSEventTypeKeyDown) return NO;
    NSEventModifierFlags flags = event.modifierFlags;
    if (flags & NSEventModifierFlagCommand) return NO;
    uint8_t modifiers = ((flags & NSEventModifierFlagShift) ? 1 : 0)
        | ((flags & NSEventModifierFlagControl) ? 2 : 0)
        | ((flags & NSEventModifierFlagOption) ? 4 : 0);
    NSString *characters = event.characters;
    uint32_t ch = characters.length == 1 ? [characters characterAtIndex:0] : 0;
    if (!sweet_macos_key(_context, VirtualKey(event), ch, modifiers)) return NO;
    [self publishToClient:sender];
    return YES;
}

- (void)applyLiveUpdate {
    if (!_context) return;
    id client = [self client];
    if (!client || IsSecureEventInputEnabled()) {
        [self discardComposition];
        return;
    }
    if (sweet_macos_apply_live(_context)) [self publishToClient:client];
}

- (void)publishToClient:(id<IMKTextInput>)client {
    NSDictionary *state = Snapshot(_context);
    NSString *commit = state[@"commit"];
    NSString *preedit = state[@"preedit"];
    NSArray *spans = state[@"spans"];
    NSUInteger caret = [state[@"caret"] unsignedIntegerValue];
    NSUInteger anchorIndex = 0;
    if (commit.length) {
        _marked = NO;
        _hasLastAnchor = NO;
        _lastPreedit = nil;
        _lastSpans = nil;
        [client insertText:commit replacementRange:NoReplacement()];
    }
    BOOL preeditUnchanged = NO;
    if (preedit.length) {
        for (NSArray<NSNumber *> *span in spans) {
            if (span[2].boolValue) anchorIndex = span[0].unsignedIntegerValue;
        }
        preeditUnchanged = _marked && _lastCaret == caret &&
            [_lastPreedit isEqualToString:preedit] && [_lastSpans isEqualToArray:spans];
        if (!preeditUnchanged) {
            NSMutableAttributedString *marked = [[NSMutableAttributedString alloc] initWithString:preedit];
            for (NSArray<NSNumber *> *span in spans) {
                NSUInteger start = span[0].unsignedIntegerValue;
                NSUInteger end = span[1].unsignedIntegerValue;
                BOOL focused = span[2].boolValue;
                NSInteger style = focused ? NSUnderlineStyleThick : NSUnderlineStyleSingle;
                [marked addAttribute:NSUnderlineStyleAttributeName value:@(style) range:NSMakeRange(start, end - start)];
            }
            _marked = YES;
            _lastPreedit = [preedit copy];
            _lastSpans = [spans copy];
            _lastCaret = caret;
            [client setMarkedText:marked
                   selectionRange:NSMakeRange(caret, 0)
                 replacementRange:NoReplacement()];
        }
    } else if (_marked) {
        _marked = NO;
        _hasLastAnchor = NO;
        _lastPreedit = nil;
        _lastSpans = nil;
        [client setMarkedText:@"" selectionRange:NSMakeRange(0, 0) replacementRange:NoReplacement()];
    }
    NSArray<NSString *> *candidates = state[@"candidates"];
    if (!candidates.count) {
        _hasLastAnchor = NO;
        [_panel hide];
        return;
    }

    NSRect anchor = NSZeroRect;
    if (_panel.visible && _hasLastAnchor && preeditUnchanged && anchorIndex == _lastAnchorIndex) {
        anchor = _lastAnchorRect;
    } else {
        [client attributesForCharacterIndex:anchorIndex lineHeightRectangle:&anchor];
        if (NSWidth(anchor) <= 0 && NSHeight(anchor) <= 0 && anchorIndex != 0) {
            [client attributesForCharacterIndex:0 lineHeightRectangle:&anchor];
        }
        if (NSWidth(anchor) <= 0 && NSHeight(anchor) <= 0) {
            _hasLastAnchor = NO;
            [_panel hide];
            return;
        }
        _lastAnchorIndex = anchorIndex;
        _lastAnchorRect = anchor;
        _hasLastAnchor = YES;
    }
    if (!_panel) {
        __weak SweetInputController *controller = self;
        _panel = [[SweetCandidatePanel alloc] initWithSelection:^(NSUInteger row) {
            [controller selectCandidateRow:row];
        }];
    }
    id selected = state[@"selected"];
    NSUInteger row = [selected isKindOfClass:NSNumber.class] ? [selected unsignedIntegerValue] : NSNotFound;
    [_panel showCandidates:candidates selectedRow:row anchor:anchor];
}

- (void)selectCandidateRow:(NSUInteger)row {
    if (!_context) return;
    id client = [self client];
    if (!client || IsSecureEventInputEnabled()) {
        [self discardComposition];
        return;
    }
    if (sweet_macos_select(_context, row)) [self publishToClient:client];
}

// The input menu matches the Windows taskbar menu. InputMethodKit asks for
// it each time the menu opens, so the check marks show the current state.
- (NSMenu *)menu {
    NSMenu *menu = [[NSMenu alloc] initWithTitle:@"Sweet IME"];
    BOOL enabled = _context && sweet_macos_enabled(_context);
    BOOL privateMode = _context && sweet_macos_private_mode(_context);
    [self addMenuItem:@"ローマ字" action:@selector(selectRoman:) checked:enabled to:menu];
    [self addMenuItem:@"直接入力" action:@selector(selectDirect:) checked:!enabled to:menu];
    [menu addItem:[NSMenuItem separatorItem]];
    [self addMenuItem:@"プライベートモード" action:@selector(togglePrivateMode:) checked:privateMode to:menu];
    // The Mavericks build ships its own settings window instead of the
    // Settings app.
#ifdef SWEET_MAVERICKS
    BOOL settings = YES;
#else
    BOOL settings = [[NSBundle mainBundle] URLForResource:@"Sweet IME Settings" withExtension:@"app"] != nil;
#endif
    if (settings) {
        [menu addItem:[NSMenuItem separatorItem]];
        [self addMenuItem:@"設定…" action:@selector(openSettings:) checked:NO to:menu];
        [self addMenuItem:@"Sweet IME について" action:@selector(openAbout:) checked:NO to:menu];
    }
    return menu;
}

- (void)addMenuItem:(NSString *)title action:(SEL)action checked:(BOOL)checked to:(NSMenu *)menu {
    NSMenuItem *item = [menu addItemWithTitle:title action:action keyEquivalent:@""];
    item.target = self;
    item.state = checked ? NSControlStateValueOn : NSControlStateValueOff;
}

- (void)setEnabledFromMenu:(BOOL)enabled {
    if (!_context || sweet_macos_enabled(_context) == enabled) return;
    // During secure input the composition is dropped, as commitComposition
    // does, instead of being inserted.
    if (!enabled && IsSecureEventInputEnabled()) [self discardComposition];
    // Turning the IME off commits the composition, as the toggle key does.
    sweet_macos_set_enabled(_context, enabled);
    if (!enabled && !IsSecureEventInputEnabled()) [self publishToClient:[self client]];
}

- (void)selectRoman:(id)sender {
    [self setEnabledFromMenu:YES];
}

- (void)selectDirect:(id)sender {
    [self setEnabledFromMenu:NO];
}

- (void)togglePrivateMode:(id)sender {
    if (!_context) return;
    if (!sweet_macos_set_private_mode(_context, !sweet_macos_private_mode(_context))) {
        NSLog(@"Sweet IME could not save the private mode setting; it applies until the input method restarts");
    }
}

- (void)openSettingsPage:(NSString *)page {
#ifdef SWEET_MAVERICKS
    // One window holds the settings and the version.
    [SweetSettingsWindow show];
    return;
#endif
    NSURL *url = [[NSBundle mainBundle] URLForResource:@"Sweet IME Settings" withExtension:@"app"];
    if (!url) return;
    // A running Settings app is only activated and keeps its arguments, so
    // it reads the page request from a file when it gets focus.
    if (page) sweet_macos_request_settings_page(page.UTF8String);
#ifdef SWEET_MAVERICKS
    [[NSWorkspace sharedWorkspace] openFile:url.path];
#else
    [[NSWorkspace sharedWorkspace] openApplicationAtURL:url
                                        configuration:[NSWorkspaceOpenConfiguration configuration]
                                    completionHandler:nil];
#endif
}

- (void)openSettings:(id)sender {
    [self openSettingsPage:nil];
}

- (void)openAbout:(id)sender {
    [self openSettingsPage:@"about"];
}

@end

static NSString *InputSourceID(NSBundle *bundle) {
    NSString *bundleID = bundle.bundleIdentifier;
    NSString *connection = [bundle objectForInfoDictionaryKey:@"InputMethodConnectionName"];
    NSDictionary *modes = [bundle objectForInfoDictionaryKey:@"ComponentInputModeDict"];
    NSArray<NSString *> *visibleModes = modes[@"tsVisibleInputModeOrderedArrayKey"];
    NSString *sourceID = visibleModes.firstObject;
    NSDictionary *mode = modes[@"tsInputModeListKey"][sourceID ?: @""];
    if (bundleID && [bundleID rangeOfString:@".inputmethod."].location != NSNotFound &&
        [connection isEqualToString:[bundleID stringByAppendingString:@"_Connection"]] &&
        [sourceID hasPrefix:[bundleID stringByAppendingString:@"."]] &&
        [mode[@"TISInputSourceID"] isEqualToString:sourceID] &&
        [mode[@"TISIntendedLanguage"] isEqualToString:@"ja"] &&
        [mode[@"tsInputModeScriptKey"] isEqualToString:@"smJapanese"] &&
        [mode[@"tsInputModeIsVisibleKey"] boolValue]) {
        return sourceID;
    }
    return nil;
}

static int CheckInputSource(NSBundle *bundle) {
    NSString *sourceID = InputSourceID(bundle);
    if (!sourceID) {
        fputs("Sweet IME has invalid input source metadata.\n", stderr);
        return EXIT_FAILURE;
    }
    NSDictionary *filter = @{(__bridge NSString *)kTISPropertyInputSourceID: sourceID};
    NSArray *sources = CFBridgingRelease(TISCreateInputSourceList((__bridge CFDictionaryRef)filter, true));
    if (!sources.count) {
        fprintf(stderr, "%s is missing from this login session.\n", sourceID.UTF8String);
        return EXIT_FAILURE;
    }
    NSArray *enabled = CFBridgingRelease(TISCreateInputSourceList((__bridge CFDictionaryRef)filter, false));
    printf("%s is %s.\n", sourceID.UTF8String, enabled.count ? "registered and enabled" : "registered but disabled");
    return EXIT_SUCCESS;
}

int main(int argc, const char *argv[]) {
    @autoreleasepool {
        NSBundle *bundle = [NSBundle mainBundle];
        if (argc == 2 && strcmp(argv[1], "--check-input-source") == 0) {
            return CheckInputSource(bundle);
        }
        if (argc == 3 && strcmp(argv[1], "--candidate-panel-preview") == 0) {
            return SweetCandidatePanelPreview([NSString stringWithUTF8String:argv[2]])
                ? EXIT_SUCCESS : EXIT_FAILURE;
        }
#ifdef SWEET_MAVERICKS
        if (argc == 2 && strcmp(argv[1], "--settings-window-smoke-test") == 0) {
            [NSApplication sharedApplication];
            BOOL ok = SweetSettingsWindowSmokeTest();
            if (!ok) fputs("Settings window smoke test failed.\n", stderr);
            return ok ? EXIT_SUCCESS : EXIT_FAILURE;
        }
#endif
        NSString *dictionary = [bundle pathForResource:@"system" ofType:@"dict"];
        if (!dictionary || !sweet_macos_load(dictionary.fileSystemRepresentation)) {
            NSLog(@"Sweet IME could not load system.dict");
            return EXIT_FAILURE;
        }
        if (argc == 2 && strcmp(argv[1], "--smoke-test") == 0) {
            NSString *controllerClass = [bundle objectForInfoDictionaryKey:@"InputMethodServerControllerClass"];
            if (!InputSourceID(bundle) ||
                ![NSClassFromString(controllerClass) isSubclassOfClass:IMKInputController.class]) {
                fputs("Sweet IME has invalid input source metadata or controller class.\n", stderr);
                return EXIT_FAILURE;
            }
            SweetContext *context = sweet_macos_new();
            if (!context) return EXIT_FAILURE;
            for (const char *key = "kana"; *key; key++) {
                if (!sweet_macos_key(context, (uint16_t)(*key - 'a' + 'A'), (uint32_t)*key, 0)) {
                    sweet_macos_free(context);
                    return EXIT_FAILURE;
                }
            }
            sweet_macos_key(context, 0x20, ' ', 0);
            NSDictionary *state = Snapshot(context);
            NSArray<NSString *> *candidates = state[@"candidates"];
            BOOL converted = [candidates containsObject:@"仮名"] &&
                             [state[@"selected"] isEqual:@0];
            for (NSUInteger row = 1; converted && row <= 2; row++) {
                converted = row < candidates.count && sweet_macos_key(context, 0x09, 0, 0);
                if (!converted) break;
                NSDictionary *next = Snapshot(context);
                converted = [next[@"candidates"] isEqual:candidates] &&
                            [next[@"selected"] isEqual:@(row)] &&
                            [next[@"preedit"] isEqual:candidates[row]];
            }
            sweet_macos_free(context);

            NSRect screen = NSMakeRect(100, 50, 800, 600);
            NSRect anchor = NSMakeRect(850, 64, 1, 20);
            NSRect small = SweetCandidatePanelFrame(2, 190, anchor, screen);
            NSRect large = SweetCandidatePanelFrame(8, 260, anchor, screen);
            BOOL fitted = NSHeight(small) < NSHeight(large) &&
                          NSWidth(small) < NSWidth(large) &&
                          NSMinY(small) >= NSMaxY(anchor) &&
                          NSContainsRect(screen, small) && NSContainsRect(screen, large);
            if (!converted || !fitted) fputs("Candidate selection or geometry smoke test failed.\n", stderr);
            return converted && fitted ? EXIT_SUCCESS : EXIT_FAILURE;
        }
        [NSApplication sharedApplication];
        NSString *connection = [bundle objectForInfoDictionaryKey:@"InputMethodConnectionName"];
        __attribute__((objc_precise_lifetime)) IMKServer *server =
            [[IMKServer alloc] initWithName:connection bundleIdentifier:bundle.bundleIdentifier];
        if (!server) return EXIT_FAILURE;
        [NSApp run];
        return EXIT_SUCCESS;
    }
}
