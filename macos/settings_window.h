#pragma once
#import <AppKit/AppKit.h>

// A small settings window for the OS X 10.9 build, which ships without the
// Settings app. It edits the same settings file.
@interface SweetSettingsWindow : NSWindowController
+ (void)show;
@end

// Builds the window without showing it and checks that it reads and saves
// settings. Changes the settings file under HOME.
BOOL SweetSettingsWindowSmokeTest(void);
