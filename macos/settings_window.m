#import "settings_window.h"

#include "bridge.h"

static const CGFloat WindowWidth = 520;
static const CGFloat Margin = 20;
static const CGFloat ContentWidth = WindowWidth - 2 * Margin;

typedef struct {
    const char *key;
    NSString *title;
    NSString *detail;
    // A setting that only matters while this one is on, or NULL.
    const char *requires;
    // A setting that turns this one off while it is on, or NULL.
    const char *suppressedBy;
} SweetFlag;

typedef struct {
    NSString *title;
    const SweetFlag *flags;
    NSUInteger count;
} SweetSection;

static const SweetFlag ConversionFlags[] = {
    {"neural", @"AI 変換を使う",
     @"文脈に合わせてニューラル言語モデル (zenz) で変換候補を選び直します。モデルは ~/Library/Application Support/SweetIME/zenz.swz に置きます。", NULL, NULL},
    {"live_conversion", @"ライブ変換", @"入力しながら漢字に変換して表示します。Enter で確定、Esc で読みに戻ります。", NULL, NULL},
    {"suggestions", @"予測変換", @"入力中に続きの候補を表示します。Tab キーで選択できます。", NULL, NULL},
    {"always_show_suggestions", @"常に予測変換を表示する",
     @"1 文字目の入力中や続きの候補が少ないときも、予測変換ウィンドウを常に表示します。", "suggestions", NULL},
    {"halfwidth_space", @"常に半角スペースを入力", @"空白を入力するときに半角にします。読みの入力中は Space で変換します。", NULL, NULL},
    {"english_words", @"英単語の判定",
     @"文の途中でもローマ字にならない英単語を変換します（例: softwarewo → softwareを）。", NULL, NULL},
    {"shift_one_word", @"Shift の英字入力を 1 単語で戻す",
     @"Shift で始めた英字のあとにローマ字が続くと自動で日本語入力に戻します（例: Googlehakensaku → Google検索）。", NULL, NULL},
    {"english_katakana", @"英単語をカタカナで出す", @"「best」→「ベスト」のようにカタカナ語を先に出します（英字は次の候補）。", NULL, NULL},
    {"dates", @"日付と時刻", @"「きょう」「あした」で日付、「いま」で時刻を候補に出します。", NULL, NULL},
    {"emoji", @"絵文字と顔文字", @"「えがお」「ねこ」で絵文字、「かお」で顔文字を候補に出します。", NULL, NULL},
    {"calculator", @"計算", @"「1+2*3=」のように = で終わる式を打つと答えを候補に出します。", NULL, NULL},
    {"show_typed_input", @"入力した文字を表示", @"変換中の文字の近くに、打ったローマ字を表示します。", NULL, NULL},
    {"undo_commit", @"確定の取り消し", @"確定した直後に Ctrl+Backspace を押すと、確定前の読みに戻します。", NULL, NULL},
};

static const SweetFlag LearningFlags[] = {
    {"private_mode", @"プライベートモード",
     @"学習・ユーザー辞書・クラウド候補・レポートを使わず、入力した内容を保存しません。", NULL, NULL},
    {"learning", @"学習する", @"選んだ候補を覚えて、次から優先します。オフにすると覚えた内容も使いません。", NULL, "private_mode"},
    {"private_fields", @"パスワード欄では学習しない",
     @"パスワード欄やプライベートウィンドウで入力した内容は覚えません。", NULL, "private_mode"},
};

static const SweetSection Sections[] = {
    {@"変換", ConversionFlags, sizeof(ConversionFlags) / sizeof(ConversionFlags[0])},
    {@"学習", LearningFlags, sizeof(LearningFlags) / sizeof(LearningFlags[0])},
};

static NSUInteger FlagCount(void) {
    NSUInteger count = 0;
    for (size_t i = 0; i < sizeof(Sections) / sizeof(Sections[0]); i++) count += Sections[i].count;
    return count;
}

static BOOL GetFlag(const char *key, BOOL *on) {
    bool value = false;
    if (!sweet_macos_get_flag(key, &value)) return NO;
    *on = value;
    return YES;
}

@interface SweetFlippedView : NSView
@end

@implementation SweetFlippedView
- (BOOL)isFlipped {
    return YES;
}
@end

static NSTextField *Label(NSString *text, NSFont *font, NSColor *color, CGFloat width) {
    NSTextField *label = [[NSTextField alloc] initWithFrame:NSMakeRect(0, 0, width, 0)];
    label.stringValue = text;
    label.font = font;
    label.textColor = color;
    label.editable = NO;
    label.selectable = NO;
    label.bezeled = NO;
    label.drawsBackground = NO;
    [label.cell setWraps:YES];
    [label.cell setLineBreakMode:NSLineBreakByWordWrapping];
    NSSize size = [label.cell cellSizeForBounds:NSMakeRect(0, 0, width, CGFLOAT_MAX)];
    label.frame = NSMakeRect(0, 0, width, ceil(size.height));
    return label;
}

@implementation SweetSettingsWindow {
    NSMutableDictionary<NSString *, NSButton *> *_checkboxes;
    NSMutableDictionary<NSString *, NSValue *> *_flags;
    NSTextField *_learnedLabel;
}

+ (instancetype)shared {
    static SweetSettingsWindow *shared;
    if (!shared) shared = [[SweetSettingsWindow alloc] init];
    return shared;
}

+ (void)show {
    SweetSettingsWindow *controller = [self shared];
    [controller refresh];
    [NSApp activateIgnoringOtherApps:YES];
    [controller.window makeKeyAndOrderFront:nil];
}

- (instancetype)init {
    NSWindow *window = [[NSWindow alloc] initWithContentRect:NSMakeRect(0, 0, WindowWidth, 560)
                                                   styleMask:NSTitledWindowMask | NSClosableWindowMask |
                                                             NSMiniaturizableWindowMask | NSResizableWindowMask
                                                     backing:NSBackingStoreBuffered
                                                       defer:YES];
    self = [super initWithWindow:window];
    if (self) {
        window.title = @"Sweet IME の設定";
        window.releasedWhenClosed = NO;
        window.minSize = NSMakeSize(WindowWidth, 300);
        window.maxSize = NSMakeSize(WindowWidth, CGFLOAT_MAX);
        _checkboxes = [NSMutableDictionary dictionary];
        _flags = [NSMutableDictionary dictionary];
        [self buildContent];
        [window center];
    }
    return self;
}

- (void)buildContent {
    SweetFlippedView *document = [[SweetFlippedView alloc] initWithFrame:NSZeroRect];
    CGFloat y = Margin;
    NSFont *headerFont = [NSFont boldSystemFontOfSize:14];
    NSFont *titleFont = [NSFont systemFontOfSize:13];
    NSFont *detailFont = [NSFont systemFontOfSize:11];
    NSColor *detailColor = NSColor.disabledControlTextColor;

    for (size_t s = 0; s < sizeof(Sections) / sizeof(Sections[0]); s++) {
        NSTextField *header = Label(Sections[s].title, headerFont, NSColor.controlTextColor, ContentWidth);
        [header setFrameOrigin:NSMakePoint(Margin, y)];
        [document addSubview:header];
        y += NSHeight(header.frame) + 8;
        for (NSUInteger i = 0; i < Sections[s].count; i++) {
            const SweetFlag *flag = &Sections[s].flags[i];
            NSString *key = @(flag->key);
            NSButton *checkbox = [[NSButton alloc] initWithFrame:NSMakeRect(Margin, y, ContentWidth, 18)];
            [checkbox setButtonType:NSSwitchButton];
            checkbox.title = flag->title;
            checkbox.font = titleFont;
            checkbox.target = self;
            checkbox.action = @selector(toggle:);
            checkbox.identifier = key;
            [document addSubview:checkbox];
            _checkboxes[key] = checkbox;
            _flags[key] = [NSValue valueWithPointer:flag];
            y += 20;
            NSTextField *detail = Label(flag->detail, detailFont, detailColor, ContentWidth - 18);
            [detail setFrameOrigin:NSMakePoint(Margin + 18, y)];
            [document addSubview:detail];
            y += NSHeight(detail.frame) + 10;
        }
        y += 8;
    }

    _learnedLabel = Label(@"", titleFont, NSColor.controlTextColor, ContentWidth);
    [_learnedLabel setFrameOrigin:NSMakePoint(Margin, y)];
    [document addSubview:_learnedLabel];
    NSButton *forget = [self buttonWithTitle:@"学習データを消去…" action:@selector(forgetLearning:)];
    [forget setFrameOrigin:NSMakePoint(Margin + ContentWidth - NSWidth(forget.frame), y - 6)];
    [document addSubview:forget];
    y += 34;

    NSTextField *about = Label(@"情報", headerFont, NSColor.controlTextColor, ContentWidth);
    [about setFrameOrigin:NSMakePoint(Margin, y)];
    [document addSubview:about];
    y += NSHeight(about.frame) + 8;
    NSString *versionText = [NSString stringWithFormat:@"Sweet IME バージョン %s（OS X 10.9 版）", sweet_macos_version()];
    NSTextField *version = Label(versionText, titleFont, NSColor.controlTextColor, ContentWidth);
    [version setFrameOrigin:NSMakePoint(Margin, y)];
    [document addSubview:version];
    y += NSHeight(version.frame) + 6;
    NSTextField *note = Label(@"設定は変更するとすぐに保存され、次のキー入力から反映されます。"
                               "辞書と AI モデルの配布元とライセンスは「ライセンス」フォルダーにあります。",
                              detailFont, detailColor, ContentWidth);
    [note setFrameOrigin:NSMakePoint(Margin, y)];
    [document addSubview:note];
    y += NSHeight(note.frame) + 10;
    NSButton *licenses = [self buttonWithTitle:@"ライセンスを開く" action:@selector(openLicenses:)];
    [licenses setFrameOrigin:NSMakePoint(Margin - 6, y)];
    [document addSubview:licenses];
    NSButton *folder = [self buttonWithTitle:@"設定フォルダーを開く" action:@selector(openSettingsFolder:)];
    [folder setFrameOrigin:NSMakePoint(NSMaxX(licenses.frame), y)];
    [document addSubview:folder];
    y += NSHeight(folder.frame) + Margin;

    document.frame = NSMakeRect(0, 0, WindowWidth, y);
    NSScrollView *scroll = [[NSScrollView alloc] initWithFrame:[self.window.contentView bounds]];
    scroll.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;
    scroll.hasVerticalScroller = YES;
    scroll.drawsBackground = NO;
    scroll.documentView = document;
    [self.window.contentView addSubview:scroll];
    // Fit the window to the content when the screen allows it.
    CGFloat available = NSHeight(NSScreen.mainScreen.visibleFrame) - 80;
    [self.window setContentSize:NSMakeSize(WindowWidth, MIN(y, MAX(available, 300)))];
    [document scrollPoint:NSZeroPoint];
}

- (NSButton *)buttonWithTitle:(NSString *)title action:(SEL)action {
    NSButton *button = [[NSButton alloc] initWithFrame:NSZeroRect];
    button.bezelStyle = NSRoundedBezelStyle;
    button.title = title;
    button.target = self;
    button.action = action;
    [button sizeToFit];
    return button;
}

- (void)refresh {
    for (NSString *key in _checkboxes) {
        BOOL on = NO;
        NSButton *checkbox = _checkboxes[key];
        if (GetFlag(key.UTF8String, &on)) {
            checkbox.state = on ? NSOnState : NSOffState;
        }
    }
    [self updateDependencies];
    int64_t learned = sweet_macos_learned_count();
    _learnedLabel.stringValue = learned < 0 ? @"学習データを読み込めませんでした。"
                                            : [NSString stringWithFormat:@"覚えた単語: %lld 件", (long long)learned];
}

- (void)updateDependencies {
    for (NSString *key in _checkboxes) {
        const SweetFlag *flag = [_flags[key] pointerValue];
        BOOL enabled = YES;
        if (flag->requires) enabled &= _checkboxes[@(flag->requires)].state == NSOnState;
        if (flag->suppressedBy) enabled &= _checkboxes[@(flag->suppressedBy)].state != NSOnState;
        _checkboxes[key].enabled = enabled;
    }
}

- (void)toggle:(NSButton *)sender {
    BOOL on = sender.state == NSOnState;
    if (!sweet_macos_set_flag(sender.identifier.UTF8String, on)) {
        sender.state = on ? NSOffState : NSOnState;
        NSAlert *alert = [[NSAlert alloc] init];
        alert.messageText = @"設定を保存できませんでした。";
        alert.informativeText = @"~/Library/Application Support/SweetIME/config.txt を読み書きできるか確認してください。";
        [alert runModal];
    }
    [self updateDependencies];
}

- (void)forgetLearning:(id)sender {
    NSAlert *alert = [[NSAlert alloc] init];
    alert.messageText = @"学習データを消去しますか？";
    alert.informativeText = @"これまでに覚えた変換をすべて消去します。元に戻すことはできません。";
    [alert addButtonWithTitle:@"消去"];
    [alert addButtonWithTitle:@"キャンセル"];
    if ([alert runModal] != NSAlertFirstButtonReturn) return;
    if (!sweet_macos_forget_learning()) {
        NSAlert *failed = [[NSAlert alloc] init];
        failed.messageText = @"学習データを消去できませんでした。";
        [failed runModal];
    }
    [self refresh];
}

- (void)openLicenses:(id)sender {
    NSString *path = [[NSBundle mainBundle] pathForResource:@"licenses" ofType:nil];
    if (path) [[NSWorkspace sharedWorkspace] openFile:path];
}

- (void)openSettingsFolder:(id)sender {
    NSString *path = [NSHomeDirectory() stringByAppendingPathComponent:@"Library/Application Support/SweetIME"];
    [[NSFileManager defaultManager] createDirectoryAtPath:path withIntermediateDirectories:YES attributes:nil error:NULL];
    [[NSWorkspace sharedWorkspace] openFile:path];
}

@end

BOOL SweetSettingsWindowSmokeTest(void) {
    SweetSettingsWindow *controller = [[SweetSettingsWindow alloc] init];
    [controller refresh];
    NSButton *dates = nil;
    NSUInteger checkboxes = 0;
    for (NSView *view in [[controller.window.contentView subviews].firstObject documentView].subviews) {
        if (![view isKindOfClass:NSButton.class] || !view.identifier) continue;
        checkboxes++;
        if ([view.identifier isEqualToString:@"dates"]) dates = (NSButton *)view;
    }
    if (checkboxes != FlagCount() || !dates) return NO;
    // A saved setting shows in the checkbox. Saving goes through the same
    // call as toggle:, which is not used here because a failure would open
    // a modal alert.
    BOOL on = YES;
    if (!sweet_macos_set_flag("dates", false)) return NO;
    [controller refresh];
    if (dates.state != NSOffState || !GetFlag("dates", &on) || on) return NO;
    if (!sweet_macos_set_flag(dates.identifier.UTF8String, true)) return NO;
    [controller refresh];
    return dates.state == NSOnState;
}
