//! Input settings and their configuration-file format.

/// Default settle delay before running background neural live refinement (0 = off).
pub const DEFAULT_LIVE_DEBOUNCE_MS: u32 = 0;
/// Upper bound accepted for `live_debounce_ms`.
pub const MAX_LIVE_DEBOUNCE_MS: u32 = 500;

pub use crate::romaji::PunctuationStyle;

/// How fast the settings app animates its controls.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AnimationSpeed {
    #[default]
    Fast,
    Normal,
    Slow,
}

impl AnimationSpeed {
    pub const ALL: [Self; 3] = [Self::Fast, Self::Normal, Self::Slow];

    pub fn id(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Normal => "normal",
            Self::Slow => "slow",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.id() == id.trim())
    }

    /// The length of one animation in seconds.
    pub fn seconds(self) -> f32 {
        match self {
            Self::Fast => 0.1,
            Self::Normal => 0.18,
            Self::Slow => 0.3,
        }
    }
}

/// How the number label in front of each candidate is shown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CandidateNumberLabelStyle {
    /// The label exactly as the candidate list provides it ("1. ").
    #[default]
    Current,
    /// "[1]" form.
    Bracket,
    /// Circled digits (1-9).
    Circled,
    /// No label.
    Hidden,
}

impl CandidateNumberLabelStyle {
    pub const ALL: [Self; 4] = [Self::Current, Self::Bracket, Self::Circled, Self::Hidden];

    pub fn id(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Bracket => "bracket",
            Self::Circled => "circled",
            Self::Hidden => "hidden",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.id() == id.trim())
    }
}

/// What `show_typed_input` displays near the composition (#396).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TypedInputStyle {
    /// Original romaji keystrokes (`konnnitiha`).
    #[default]
    Romaji,
    /// Hiragana reading (`こんにちは`), matching what Backspace deletes.
    Reading,
}

impl TypedInputStyle {
    pub const ALL: [Self; 2] = [Self::Romaji, Self::Reading];

    pub fn id(self) -> &'static str {
        match self {
            Self::Romaji => "romaji",
            Self::Reading => "reading",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Romaji => "ローマ字",
            Self::Reading => "ひらがな読み",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.id() == id.trim())
    }
}

/// The font weight used for the candidate window's text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CandidateFontWeight {
    /// Whatever weight the configured font string specifies.
    #[default]
    Current,
    Light,
    Normal,
    Medium,
    Semibold,
    Bold,
}

impl CandidateFontWeight {
    pub const ALL: [Self; 6] = [
        Self::Current,
        Self::Light,
        Self::Normal,
        Self::Medium,
        Self::Semibold,
        Self::Bold,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Light => "light",
            Self::Normal => "normal",
            Self::Medium => "medium",
            Self::Semibold => "semibold",
            Self::Bold => "bold",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.id() == id.trim())
    }

    /// The Pango weight value, or 0 for Current (no override).
    pub fn pango_weight(self) -> u32 {
        match self {
            Self::Current => 0,
            Self::Light => 300,
            Self::Normal => 400,
            Self::Medium => 500,
            Self::Semibold => 600,
            Self::Bold => 700,
        }
    }
}

/// Which theme colour the reading (preedit) line in the candidate window uses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReadingColor {
    /// The main text colour (the current look).
    #[default]
    Text,
    /// The sub colour used for labels and the footer.
    Sub,
    /// The accent colour.
    Accent,
}

impl ReadingColor {
    pub const ALL: [Self; 3] = [Self::Text, Self::Sub, Self::Accent];

    pub fn id(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Sub => "sub",
            Self::Accent => "accent",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.id() == id.trim())
    }

    /// The code passed to the native UI: 0 text, 1 sub, 2 accent.
    pub fn code(self) -> u32 {
        match self {
            Self::Text => 0,
            Self::Sub => 1,
            Self::Accent => 2,
        }
    }
}

/// How the fcitx5 candidate window appears (#195 M2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AppearanceAnimation {
    /// Fade in and out (the current look, with `window_fade`).
    #[default]
    Fade,
    /// Appear and disappear at once.
    None,
    /// Grow from the caret side while fading in.
    Grow,
}

impl AppearanceAnimation {
    pub const ALL: [Self; 3] = [Self::Fade, Self::None, Self::Grow];

    pub fn id(self) -> &'static str {
        match self {
            Self::Fade => "fade",
            Self::None => "none",
            Self::Grow => "grow",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.id() == id.trim())
    }

    /// The code passed to the native UI: 0 fade, 1 none, 2 grow.
    pub fn code(self) -> u32 {
        match self {
            Self::Fade => 0,
            Self::None => 1,
            Self::Grow => 2,
        }
    }
}

/// Direction of a gradient in the fcitx5 candidate window (#195 M2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GradientDirection {
    #[default]
    Vertical,
    Horizontal,
    Diagonal,
}

impl GradientDirection {
    pub const ALL: [Self; 3] = [Self::Vertical, Self::Horizontal, Self::Diagonal];

    pub fn id(self) -> &'static str {
        match self {
            Self::Vertical => "vertical",
            Self::Horizontal => "horizontal",
            Self::Diagonal => "diagonal",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.id() == id.trim())
    }

    /// The code passed to the native UI: 0 vertical, 1 horizontal, 2 diagonal.
    pub fn code(self) -> u32 {
        match self {
            Self::Vertical => 0,
            Self::Horizontal => 1,
            Self::Diagonal => 2,
        }
    }
}

/// Where the page indicator sits in the fcitx5 candidate window (#195 M3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PageIndicatorPosition {
    #[default]
    BottomRight,
    BottomLeft,
    TopRight,
    TopLeft,
    Hidden,
}

impl PageIndicatorPosition {
    pub const ALL: [Self; 5] = [
        Self::BottomRight,
        Self::BottomLeft,
        Self::TopRight,
        Self::TopLeft,
        Self::Hidden,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::BottomRight => "bottom-right",
            Self::BottomLeft => "bottom-left",
            Self::TopRight => "top-right",
            Self::TopLeft => "top-left",
            Self::Hidden => "hidden",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.id() == id.trim())
    }

    /// The code passed to the native UI: 0 bottom-right, 1 bottom-left,
    /// 2 top-right, 3 top-left, 4 hidden.
    pub fn code(self) -> u32 {
        match self {
            Self::BottomRight => 0,
            Self::BottomLeft => 1,
            Self::TopRight => 2,
            Self::TopLeft => 3,
            Self::Hidden => 4,
        }
    }
}

/// What the page indicator in the fcitx5 candidate window shows (#195 M3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PageIndicatorStyle {
    /// The current aux text: the selected position over the total for
    /// conversion candidates (for example `1 / 9`), the `Tab` hint for
    /// predictions.
    #[default]
    Current,
    /// Page numbers, as `1 / 3`, for predictions too.
    Page,
    /// The selected position over the total, as `4 / 25`, for predictions
    /// too (where `Current` shows the `Tab` hint instead).
    Count,
}

impl PageIndicatorStyle {
    pub const ALL: [Self; 3] = [Self::Current, Self::Page, Self::Count];

    pub fn id(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Page => "page",
            Self::Count => "count",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.id() == id.trim())
    }

    /// The code passed to the native UI: 0 current, 1 page, 2 count.
    pub fn code(self) -> u32 {
        match self {
            Self::Current => 0,
            Self::Page => 1,
            Self::Count => 2,
        }
    }
}

/// How the background image fills the fcitx5 candidate window (#195 M3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BackgroundImageFit {
    /// Scale to cover the window, cropping the overflow.
    #[default]
    Cover,
    /// Scale to fit inside the window, keeping the aspect ratio.
    Contain,
    /// Stretch to the window, ignoring the aspect ratio.
    Stretch,
}

impl BackgroundImageFit {
    pub const ALL: [Self; 3] = [Self::Cover, Self::Contain, Self::Stretch];

    pub fn id(self) -> &'static str {
        match self {
            Self::Cover => "cover",
            Self::Contain => "contain",
            Self::Stretch => "stretch",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.id() == id.trim())
    }

    /// The code passed to the native UI: 0 cover, 1 contain, 2 stretch.
    pub fn code(self) -> u32 {
        match self {
            Self::Cover => 0,
            Self::Contain => 1,
            Self::Stretch => 2,
        }
    }
}

/// How the Windows taskbar draws the input mode icon ("あ" / "A").
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ModeIconStyle {
    /// The glyph alone, in the taskbar's text colour (the current look).
    #[default]
    Current,
    /// A white glyph on a rounded square.
    Badge,
    /// A white glyph on a circle.
    Circle,
    /// The user's own images (`mode-icon-on.png` / `mode-icon-off.png`).
    Custom,
}

impl ModeIconStyle {
    pub const ALL: [Self; 4] = [Self::Current, Self::Badge, Self::Circle, Self::Custom];

    pub fn id(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Badge => "badge",
            Self::Circle => "circle",
            Self::Custom => "custom",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.id() == id.trim())
    }

    /// Fill behind the glyph of [`Self::Badge`] and [`Self::Circle`]: the
    /// app icon's candy pink while the IME is on, a neutral grey while off.
    pub fn shape_rgb(on: bool) -> (u8, u8, u8) {
        if on { (226, 38, 112) } else { (96, 96, 104) }
    }

    /// The glyph's size as a fraction of the icon on [`Self::Badge`] and
    /// [`Self::Circle`], smaller than without a shape so it stays inside.
    pub const BADGE_GLYPH_SCALE: f32 = 0.72;
    pub const CIRCLE_GLYPH_SCALE: f32 = 0.66;

    /// Corner radius of [`Self::Badge`] as a fraction of the icon's side.
    pub const BADGE_RADIUS: f32 = 0.22;
}

/// Which icon the settings app shows in its title bar and taskbar button.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AppIconStyle {
    /// The bundled strawberry icon (the current look).
    #[default]
    Default,
    /// The bundled icon in other colours.
    Mint,
    Soda,
    Lavender,
    Mono,
    /// The user's own image (`app-icon.png`).
    Custom,
}

impl AppIconStyle {
    pub const ALL: [Self; 6] = [
        Self::Default,
        Self::Mint,
        Self::Soda,
        Self::Lavender,
        Self::Mono,
        Self::Custom,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Mint => "mint",
            Self::Soda => "soda",
            Self::Lavender => "lavender",
            Self::Mono => "mono",
            Self::Custom => "custom",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.id() == id.trim())
    }
}

/// A punctuation or bracket category that can trigger auto-commit when typed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoCommitSymbol {
    Comma,
    Period,
    OpenCorner,
    CloseCorner,
    OpenParen,
    CloseParen,
    Exclamation,
    Question,
}

impl AutoCommitSymbol {
    pub const ALL: [Self; 8] = [
        Self::Comma,
        Self::Period,
        Self::OpenCorner,
        Self::CloseCorner,
        Self::OpenParen,
        Self::CloseParen,
        Self::Exclamation,
        Self::Question,
    ];

    pub const fn bit(self) -> u8 {
        match self {
            Self::Comma => 1 << 0,
            Self::Period => 1 << 1,
            Self::OpenCorner => 1 << 2,
            Self::CloseCorner => 1 << 3,
            Self::OpenParen => 1 << 4,
            Self::CloseParen => 1 << 5,
            Self::Exclamation => 1 << 6,
            Self::Question => 1 << 7,
        }
    }

    pub const fn id(self) -> &'static str {
        match self {
            Self::Comma => "comma",
            Self::Period => "period",
            Self::OpenCorner => "open_corner",
            Self::CloseCorner => "close_corner",
            Self::OpenParen => "open_paren",
            Self::CloseParen => "close_paren",
            Self::Exclamation => "exclamation",
            Self::Question => "question",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Comma => "、",
            Self::Period => "。",
            Self::OpenCorner => "「",
            Self::CloseCorner => "」",
            Self::OpenParen => "（",
            Self::CloseParen => "）",
            Self::Exclamation => "！",
            Self::Question => "？",
        }
    }

    pub fn from_token(token: &str) -> Option<Self> {
        match token.trim() {
            "comma" | "、" | "，" | "," => Some(Self::Comma),
            "period" | "。" | "．" | "." => Some(Self::Period),
            "open_corner" | "「" | "『" | "[" => Some(Self::OpenCorner),
            "close_corner" | "」" | "』" | "]" => Some(Self::CloseCorner),
            "open_paren" | "（" | "(" => Some(Self::OpenParen),
            "close_paren" | "）" | ")" => Some(Self::CloseParen),
            "exclamation" | "！" | "!" => Some(Self::Exclamation),
            "question" | "？" | "?" => Some(Self::Question),
            _ => None,
        }
    }

    /// Maps an emitted punctuation or bracket character to its category.
    pub const fn from_emitted(ch: char) -> Option<Self> {
        match ch {
            '、' | '，' => Some(Self::Comma),
            '。' | '．' => Some(Self::Period),
            '「' | '『' => Some(Self::OpenCorner),
            '」' | '』' => Some(Self::CloseCorner),
            '（' | '(' => Some(Self::OpenParen),
            '）' | ')' => Some(Self::CloseParen),
            '！' | '!' => Some(Self::Exclamation),
            '？' | '?' => Some(Self::Question),
            _ => None,
        }
    }
}

/// Bitset of punctuation and bracket categories that trigger auto-commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AutoCommitSymbols(u8);

impl Default for AutoCommitSymbols {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl AutoCommitSymbols {
    pub const NONE: Self = Self(0);
    /// Default target set: `、` `。` `「` `」` `（` `）`.
    pub const DEFAULT: Self = Self(
        AutoCommitSymbol::Comma.bit()
            | AutoCommitSymbol::Period.bit()
            | AutoCommitSymbol::OpenCorner.bit()
            | AutoCommitSymbol::CloseCorner.bit()
            | AutoCommitSymbol::OpenParen.bit()
            | AutoCommitSymbol::CloseParen.bit(),
    );

    pub const fn contains(self, symbol: AutoCommitSymbol) -> bool {
        (self.0 & symbol.bit()) != 0
    }

    pub fn set(&mut self, symbol: AutoCommitSymbol, enabled: bool) {
        if enabled {
            self.0 |= symbol.bit();
        } else {
            self.0 &= !symbol.bit();
        }
    }

    pub const fn with(self, symbol: AutoCommitSymbol) -> Self {
        Self(self.0 | symbol.bit())
    }

    pub const fn without(self, symbol: AutoCommitSymbol) -> Self {
        Self(self.0 & !symbol.bit())
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub fn matches_emitted(self, ch: char) -> bool {
        AutoCommitSymbol::from_emitted(ch).is_some_and(|s| self.contains(s))
    }

    pub fn ids(self) -> Vec<&'static str> {
        AutoCommitSymbol::ALL
            .into_iter()
            .filter(|&s| self.contains(s))
            .map(AutoCommitSymbol::id)
            .collect()
    }

    pub fn to_text(self) -> String {
        let ids = self.ids();
        if ids.is_empty() {
            "none".to_owned()
        } else {
            ids.join(",")
        }
    }

    /// Parses comma/whitespace-separated IDs (or `"none"`), or a compact string
    /// of Japanese symbols such as `"、。「」（）"`. Returns `None` if nothing
    /// valid was recognized (so callers can fall back to [`Self::DEFAULT`]).
    pub fn parse(text: &str) -> Option<Self> {
        let trimmed = text.trim();
        if trimmed.eq_ignore_ascii_case("none") || trimmed.is_empty() {
            return Some(Self::NONE);
        }
        let mut bits = 0u8;
        let mut matched_any = false;
        for part in trimmed.split([',', ' ', '\t']).filter(|p| !p.is_empty()) {
            if let Some(sym) = AutoCommitSymbol::from_token(part) {
                bits |= sym.bit();
                matched_any = true;
            } else if part
                .chars()
                .all(|c| AutoCommitSymbol::from_emitted(c).is_some())
            {
                for c in part.chars() {
                    if let Some(sym) = AutoCommitSymbol::from_emitted(c) {
                        bits |= sym.bit();
                        matched_any = true;
                    }
                }
            }
        }
        matched_any.then_some(Self(bits))
    }
}

/// User-facing behaviour switches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    /// Show the converted text while typing; Enter commits it.
    pub live_conversion: bool,
    /// Wait time in milliseconds before running background live refinement (0 disables debounce).
    pub live_debounce_ms: u32,
    /// Automatically commit the active conversion when one of the selected
    /// punctuation marks or brackets is typed, appending that symbol.
    pub auto_commit_punctuation: bool,
    /// Which punctuation marks and brackets trigger [`Self::auto_commit_punctuation`].
    pub auto_commit_symbols: AutoCommitSymbols,
    /// Show predictions while typing.
    pub suggestions: bool,
    /// Insert an ASCII space when Space is pressed with no active reading.
    pub halfwidth_space: bool,
    /// Emit half-width ASCII symbols (`(`, `)`, `!`, `?`, `@`, ...) instead of
    /// full-width Japanese symbols while typing. Space still offers full-width
    /// candidates.
    pub halfwidth_symbols: bool,
    /// Repeated F6-F10 presses change the reading a step at a time, as in
    /// Microsoft IME, instead of showing the same transliteration again.
    pub stepwise_transliteration: bool,
    /// Comma and period that `,` and `.` (and the kana keyboard's 、 and 。)
    /// enter.
    pub punctuation_style: PunctuationStyle,
    /// Keep showing predictive suggestions even on 1-char readings or when
    /// dictionary completions are sparse.
    pub always_show_suggestions: bool,
    /// Add Simeji kaomoji candidates to desktop Space conversions.
    pub simeji_cloud: bool,
    /// Add conversions from the Google CGI API for Japanese Input to desktop
    /// Space conversions.
    pub google_cloud: bool,
    /// Show the original input alongside the Windows composition.
    pub show_typed_input: bool,
    /// Whether `show_typed_input` shows romaji keystrokes or the hiragana reading.
    pub typed_input_style: TypedInputStyle,
    /// Rerank conversions with the neural model when it is installed.
    pub neural: bool,
    /// Learn from chosen candidates and prefer them later.
    pub learning: bool,
    /// Do not use learned words or the user dictionary, and store nothing
    /// the user types (learning, reports, feedback and cloud candidates).
    pub private_mode: bool,
    /// Show "あ" / "A" near the caret when the input mode changes.
    pub mode_indicator: bool,
    /// Look of the Windows taskbar's input mode icon.
    pub mode_icon_style: ModeIconStyle,
    /// Icon of the settings app's window.
    pub app_icon_style: AppIconStyle,
    /// Colors of the candidate window and the mode badge.
    pub theme: crate::Theme,
    /// Fade the candidate window in and out when appearing/disappearing.
    pub window_fade: bool,
    /// Speed of the settings app's animations, which run with `window_fade`.
    pub animation_speed: AnimationSpeed,
    /// Animate a rainbow border on the Windows candidate window.
    pub gaming_mode: bool,
    /// Corner radius of the fcitx5 candidate window, in pixels (0..=16).
    pub candidate_corner_radius: u8,
    /// Corner radius of the selected candidate row, in tenths of a pixel (0..=160; config 0.0..=16.0).
    pub candidate_selection_corner_radius: u16,
    /// Gap between candidate rows in the vertical candidate window, in tenths of a pixel (0..=160; config 0.0..=16.0).
    pub candidate_row_gap: u16,
    /// Draw separator lines between candidate rows in the vertical candidate window.
    pub candidate_separator: bool,
    /// Show the conversion with its segment boundaries above the candidates
    /// in the fcitx5 candidate window, for clients that cannot show them.
    pub candidate_segment_preview: bool,
    /// How the number label in front of each candidate is shown.
    pub candidate_number_label_style: CandidateNumberLabelStyle,
    /// Font weight of the candidate window's text.
    pub candidate_font_weight: CandidateFontWeight,
    /// Show the accent bar on the selected candidate row (it is part of the current look).
    pub candidate_accent_bar: bool,
    /// Width of the accent bar, in tenths of a pixel (10..=80; config 1.0..=8.0).
    pub candidate_accent_bar_width: u16,
    /// Size of the reading (preedit) line in the candidate window, in percent (50..=200; config 0.5..=2.0).
    pub candidate_reading_size: u16,
    /// Colour of the reading (preedit) line in the candidate window.
    pub candidate_reading_color: ReadingColor,
    /// Border width of the fcitx5 candidate window, in tenths of a pixel (5..=30; config 0.5..=3.0).
    pub candidate_border_width: u16,
    /// Strength of the fcitx5 candidate window's drop shadow, in percent (0..=200; 100 is the default).
    pub candidate_shadow: u16,
    /// Border width of the fcitx5 candidate window in gaming mode, in tenths of a pixel (5..=30; config 0.5..=3.0).
    pub candidate_gaming_border_width: u16,
    /// Slide the selection highlight between candidate rows (fcitx5, #195 M2).
    pub candidate_highlight_slide: bool,
    /// Speed of the gaming-mode rainbow border, in percent (0..=300; config 0.0..=3.0).
    pub candidate_rainbow_speed: u16,
    /// How the fcitx5 candidate window appears.
    pub candidate_appearance_animation: AppearanceAnimation,
    /// Paint the fcitx5 candidate window background as a gradient.
    pub candidate_background_gradient: bool,
    /// Far end of the background gradient.
    pub candidate_background_gradient_color: [u8; 3],
    /// Direction of the background gradient.
    pub candidate_background_gradient_direction: GradientDirection,
    /// Paint the selected candidate row as a gradient.
    pub candidate_selection_gradient: bool,
    /// Far end of the selection gradient.
    pub candidate_selection_gradient_color: [u8; 3],
    /// Direction of the selection gradient.
    pub candidate_selection_gradient_direction: GradientDirection,
    /// Direction the gaming-mode rainbow border travels.
    pub candidate_gaming_direction: GradientDirection,
    /// Use [`Self::candidate_gaming_colors`] instead of the built-in rainbow.
    pub candidate_gaming_custom_colors: bool,
    /// The four gaming-mode rainbow colours (config `candidate_gaming_color_1`..`_4`).
    pub candidate_gaming_colors: [[u8; 3]; 4],
    /// Show the supplement (footer) line of the fcitx5 candidate window.
    pub candidate_supplement_show: bool,
    /// Size of the supplement line, in percent (50..=200; config 0.5..=2.0).
    pub candidate_supplement_size: u16,
    /// Colour of the supplement line.
    pub candidate_supplement_color: ReadingColor,
    /// Colour of the focused segment's underline in the segment preview.
    /// The client-side preedit underline cannot be styled through fcitx5.
    pub candidate_preedit_underline_color: ReadingColor,
    /// Width of that underline, in percent (25..=400; config 0.25..=4.0).
    pub candidate_preedit_underline_width: u16,
    /// Where the page indicator sits in the fcitx5 candidate window (#195 M3).
    pub candidate_page_indicator_position: PageIndicatorPosition,
    /// What the page indicator shows.
    pub candidate_page_indicator_style: PageIndicatorStyle,
    /// Strength of the candidate text shadow, in percent (0..=200; config 0.0..=2.0).
    pub candidate_text_shadow: u16,
    /// Width of the candidate text outline, in tenths of a pixel (0..=30; config 0.0..=3.0).
    pub candidate_text_outline_width: u16,
    /// Blur what is behind the fcitx5 candidate window where the compositor
    /// supports it (Wayland `ext-background-effect`; no strength, no X11).
    pub candidate_background_blur: bool,
    /// How the background image fills the candidate window. The image itself
    /// is `background_image` in `[options]`, outside [`Options`].
    pub candidate_background_image_fit: BackgroundImageFit,
    /// Opacity of the background image, in percent (0..=100; config 0.0..=1.0).
    pub candidate_background_image_opacity: u16,
    /// Candidates per page (1..=9). Behaviour, not display: theme bundles
    /// neither export nor import it.
    pub candidate_page_size: u8,
    /// Widest the fcitx5 candidate window may grow, in pixels (0 = no limit,
    /// otherwise 200..=2000). Not part of theme bundles. Writers omit the
    /// key when it is 0, and normalize any other value into range.
    pub candidate_max_width: u16,
    /// Columns of the vertical candidate grid (1..=4). Behaviour, not
    /// display: theme bundles neither export nor import it.
    pub candidate_columns: u8,
    /// Show the page progress bar in the fcitx5 candidate window.
    pub candidate_scrollbar_show: bool,
    /// Width of the page progress bar, in tenths of a pixel (10..=120; config 1.0..=12.0).
    pub candidate_scrollbar_width: u16,
    /// Look for a newer release on GitHub (settings app and sign-in).
    pub update_check: bool,
    /// Offer dates and times for readings such as きょう and いま.
    pub dates: bool,
    /// Offer emoji and kaomoji for readings such as えがお and かお.
    pub emoji: bool,
    /// Offer the value of arithmetic typed with a trailing = (1+2=).
    pub calculator: bool,
    /// Ctrl+Backspace right after committing goes back to the reading.
    pub undo_commit: bool,
    /// Learn nothing in password fields and private browser windows.
    pub private_fields: bool,
    /// Recognize common English words typed as their spelling, also inside
    /// a sentence, and learn words fixed with F10.
    pub english_words: bool,
    /// Show such a word as its katakana loanword first (best -> ベスト),
    /// with the spelling as the next candidate.
    pub english_katakana: bool,
    /// A word started with Shift ends by itself once Japanese follows it
    /// ("Googlehakensaku" -> Google, then はけんさく).
    pub shift_one_word: bool,
    /// Automatically reduce CPU/memory usage (neural live refinement, threads,
    /// typo budget, and animations) when the system is under heavy load.
    pub auto_low_load: bool,
    /// Numeric keypad keys pressed with no reading go to the application
    /// unchanged (half-width digits and operators).
    pub numpad_direct: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            live_conversion: true,
            live_debounce_ms: DEFAULT_LIVE_DEBOUNCE_MS,
            auto_commit_punctuation: false,
            auto_commit_symbols: AutoCommitSymbols::DEFAULT,
            suggestions: true,
            always_show_suggestions: false,
            // Android's Japanese keyboard already uses ASCII space by default.
            halfwidth_space: cfg!(target_os = "android"),
            halfwidth_symbols: false,
            stepwise_transliteration: false,
            punctuation_style: PunctuationStyle::Japanese,
            simeji_cloud: false,
            google_cloud: false,
            show_typed_input: false,
            typed_input_style: TypedInputStyle::Romaji,
            neural: true,
            learning: true,
            private_mode: false,
            mode_indicator: true,
            mode_icon_style: ModeIconStyle::Current,
            app_icon_style: AppIconStyle::Default,
            theme: crate::Theme::Default,
            window_fade: true,
            animation_speed: AnimationSpeed::Fast,
            gaming_mode: false,
            candidate_corner_radius: 8,
            candidate_selection_corner_radius: 50,
            candidate_row_gap: 20,
            candidate_separator: false,
            candidate_segment_preview: false,
            candidate_number_label_style: CandidateNumberLabelStyle::Current,
            candidate_font_weight: CandidateFontWeight::Current,
            candidate_accent_bar: true,
            candidate_accent_bar_width: 30,
            candidate_reading_size: 100,
            candidate_reading_color: ReadingColor::Text,
            candidate_border_width: 10,
            candidate_shadow: 100,
            candidate_gaming_border_width: 18,
            candidate_highlight_slide: true,
            candidate_rainbow_speed: 100,
            candidate_appearance_animation: AppearanceAnimation::Fade,
            candidate_background_gradient: false,
            candidate_background_gradient_color: [0x3a, 0x3a, 0x52],
            candidate_background_gradient_direction: GradientDirection::Vertical,
            candidate_selection_gradient: false,
            candidate_selection_gradient_color: [0x2a, 0x4a, 0x6a],
            candidate_selection_gradient_direction: GradientDirection::Vertical,
            candidate_gaming_direction: GradientDirection::Diagonal,
            candidate_gaming_custom_colors: false,
            candidate_gaming_colors: [[255, 0, 0], [255, 255, 0], [0, 255, 0], [0, 0, 255]],
            candidate_supplement_show: true,
            candidate_supplement_size: 100,
            candidate_supplement_color: ReadingColor::Sub,
            candidate_preedit_underline_color: ReadingColor::Accent,
            candidate_preedit_underline_width: 100,
            candidate_page_indicator_position: PageIndicatorPosition::BottomRight,
            candidate_page_indicator_style: PageIndicatorStyle::Current,
            candidate_text_shadow: 0,
            candidate_text_outline_width: 0,
            candidate_background_blur: true,
            candidate_background_image_fit: BackgroundImageFit::Cover,
            candidate_background_image_opacity: 100,
            candidate_page_size: 9,
            candidate_max_width: 0,
            candidate_columns: 1,
            candidate_scrollbar_show: false,
            candidate_scrollbar_width: 40,
            update_check: true,
            dates: true,
            emoji: true,
            calculator: true,
            undo_commit: true,
            private_fields: true,
            english_words: true,
            english_katakana: true,
            shift_one_word: true,
            auto_low_load: true,
            numpad_direct: false,
        }
    }
}

impl Options {
    /// `candidate_max_width` as it takes effect: 0 (no limit) stays 0, any
    /// other value is clamped to 200..=2000. Parsing and every writer go
    /// through this, so a value built in code cannot bypass the range.
    pub fn normalized_candidate_max_width(&self) -> u16 {
        match self.candidate_max_width {
            0 => 0,
            n => n.clamp(200, 2000),
        }
    }

    /// Maximum supported value for [`Options::live_debounce_ms`].
    pub const MAX_LIVE_DEBOUNCE_MS: u32 = MAX_LIVE_DEBOUNCE_MS;

    /// Whether a Space conversion asks a cloud service for candidates
    /// (Simeji kaomoji or Google conversions).
    pub fn cloud_candidates(&self) -> bool {
        self.simeji_cloud || self.google_cloud
    }

    /// Parses `key = value` lines (`#` comments). Unknown keys are ignored.
    pub fn parse(text: &str) -> Self {
        let mut o = Self::default();
        let mut selection_radius_seen = false;
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            // Strip a trailing `# comment`, but keep a leading `#rrggbb`
            // colour value (the colour keys below).
            let v = v.trim();
            let v = if v.starts_with('#') {
                v.split_whitespace().next().unwrap_or("")
            } else {
                v.split('#').next().unwrap_or("").trim()
            };
            let on = matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "on" | "yes");
            match k.trim() {
                "live_conversion" => o.live_conversion = on,
                "live_debounce_ms" => {
                    if let Ok(ms) = v.trim().parse::<u32>() {
                        o.live_debounce_ms = ms.min(MAX_LIVE_DEBOUNCE_MS);
                    }
                }
                "auto_commit_punctuation" => o.auto_commit_punctuation = on,
                "auto_commit_symbols" => {
                    o.auto_commit_symbols = AutoCommitSymbols::parse(v).unwrap_or_default()
                }
                "suggestions" => o.suggestions = on,
                "halfwidth_space" => o.halfwidth_space = on,
                "halfwidth_symbols" => o.halfwidth_symbols = on,
                "stepwise_transliteration" => o.stepwise_transliteration = on,
                "punctuation_style" => {
                    o.punctuation_style = PunctuationStyle::from_id(v).unwrap_or_default()
                }
                "always_show_suggestions" => o.always_show_suggestions = on,
                "simeji_cloud" => o.simeji_cloud = on,
                "google_cloud" => o.google_cloud = on,
                "show_typed_input" => o.show_typed_input = on,
                "typed_input_style" => {
                    o.typed_input_style = TypedInputStyle::from_id(v).unwrap_or_default()
                }
                "neural" => o.neural = on,
                "learning" => o.learning = on,
                "private_mode" => o.private_mode = on,
                "mode_indicator" => o.mode_indicator = on,
                "mode_icon_style" => {
                    o.mode_icon_style = ModeIconStyle::from_id(v).unwrap_or_default()
                }
                "app_icon_style" => o.app_icon_style = AppIconStyle::from_id(v).unwrap_or_default(),
                "theme" => o.theme = crate::Theme::from_id(v).unwrap_or_default(),
                "window_fade" => o.window_fade = on,
                "animation_speed" => {
                    o.animation_speed = AnimationSpeed::from_id(v).unwrap_or_default()
                }
                "gaming_mode" => o.gaming_mode = on,
                "candidate_corner_radius" => {
                    if let Ok(x) = v.trim().parse::<u8>() {
                        o.candidate_corner_radius = x.min(16);
                    }
                }
                "candidate_selection_corner_radius" => {
                    if let Some(x) = v.trim().parse::<f32>().ok().filter(|x| x.is_finite()) {
                        o.candidate_selection_corner_radius =
                            (x * 10.0).round().clamp(0.0, 160.0) as u16;
                        selection_radius_seen = true;
                    }
                }
                "candidate_row_gap" => {
                    if let Some(x) = v.trim().parse::<f32>().ok().filter(|x| x.is_finite()) {
                        o.candidate_row_gap = (x * 10.0).round().clamp(0.0, 160.0) as u16;
                    }
                }
                "candidate_separator" => o.candidate_separator = on,
                "candidate_segment_preview" => o.candidate_segment_preview = on,
                "candidate_number_label_style" => {
                    o.candidate_number_label_style =
                        CandidateNumberLabelStyle::from_id(v).unwrap_or_default()
                }
                "candidate_font_weight" => {
                    o.candidate_font_weight = CandidateFontWeight::from_id(v).unwrap_or_default()
                }
                "candidate_accent_bar" => o.candidate_accent_bar = on,
                "candidate_accent_bar_width" => {
                    if let Some(x) = v.trim().parse::<f32>().ok().filter(|x| x.is_finite()) {
                        o.candidate_accent_bar_width = (x * 10.0).round().clamp(10.0, 80.0) as u16;
                    }
                }
                "candidate_reading_size" => {
                    if let Some(x) = v.trim().parse::<f32>().ok().filter(|x| x.is_finite()) {
                        o.candidate_reading_size = (x * 100.0).round().clamp(50.0, 200.0) as u16;
                    }
                }
                "candidate_reading_color" => {
                    o.candidate_reading_color = ReadingColor::from_id(v).unwrap_or_default()
                }
                "candidate_border_width" => {
                    if let Some(x) = v.trim().parse::<f32>().ok().filter(|x| x.is_finite()) {
                        o.candidate_border_width = (x * 10.0).round().clamp(5.0, 30.0) as u16;
                    }
                }
                "candidate_shadow" => {
                    if let Some(x) = v.trim().parse::<f32>().ok().filter(|x| x.is_finite()) {
                        o.candidate_shadow = (x * 100.0).round().clamp(0.0, 200.0) as u16;
                    }
                }
                "candidate_gaming_border_width" => {
                    if let Some(x) = v.trim().parse::<f32>().ok().filter(|x| x.is_finite()) {
                        o.candidate_gaming_border_width =
                            (x * 10.0).round().clamp(5.0, 30.0) as u16;
                    }
                }
                "candidate_highlight_slide" => o.candidate_highlight_slide = on,
                "candidate_rainbow_speed" => {
                    if let Some(x) = v.trim().parse::<f32>().ok().filter(|x| x.is_finite()) {
                        o.candidate_rainbow_speed = (x * 100.0).round().clamp(0.0, 300.0) as u16;
                    }
                }
                "candidate_appearance_animation" => {
                    o.candidate_appearance_animation =
                        AppearanceAnimation::from_id(v).unwrap_or_default()
                }
                "candidate_background_gradient" => o.candidate_background_gradient = on,
                "candidate_background_gradient_color" => {
                    if let Some(c) = crate::theme::parse_hex(v) {
                        o.candidate_background_gradient_color = c;
                    }
                }
                "candidate_background_gradient_direction" => {
                    o.candidate_background_gradient_direction =
                        GradientDirection::from_id(v).unwrap_or_default()
                }
                "candidate_selection_gradient" => o.candidate_selection_gradient = on,
                "candidate_selection_gradient_color" => {
                    if let Some(c) = crate::theme::parse_hex(v) {
                        o.candidate_selection_gradient_color = c;
                    }
                }
                "candidate_selection_gradient_direction" => {
                    o.candidate_selection_gradient_direction =
                        GradientDirection::from_id(v).unwrap_or_default()
                }
                "candidate_gaming_direction" => {
                    o.candidate_gaming_direction =
                        GradientDirection::from_id(v).unwrap_or(GradientDirection::Diagonal)
                }
                "candidate_gaming_custom_colors" => o.candidate_gaming_custom_colors = on,
                "candidate_gaming_color_1" => {
                    if let Some(c) = crate::theme::parse_hex(v) {
                        o.candidate_gaming_colors[0] = c;
                    }
                }
                "candidate_gaming_color_2" => {
                    if let Some(c) = crate::theme::parse_hex(v) {
                        o.candidate_gaming_colors[1] = c;
                    }
                }
                "candidate_gaming_color_3" => {
                    if let Some(c) = crate::theme::parse_hex(v) {
                        o.candidate_gaming_colors[2] = c;
                    }
                }
                "candidate_gaming_color_4" => {
                    if let Some(c) = crate::theme::parse_hex(v) {
                        o.candidate_gaming_colors[3] = c;
                    }
                }
                "candidate_supplement_show" => o.candidate_supplement_show = on,
                "candidate_supplement_size" => {
                    if let Some(x) = v.trim().parse::<f32>().ok().filter(|x| x.is_finite()) {
                        o.candidate_supplement_size = (x * 100.0).round().clamp(50.0, 200.0) as u16;
                    }
                }
                "candidate_supplement_color" => {
                    o.candidate_supplement_color =
                        ReadingColor::from_id(v).unwrap_or(ReadingColor::Sub)
                }
                "candidate_preedit_underline_color" => {
                    o.candidate_preedit_underline_color =
                        ReadingColor::from_id(v).unwrap_or(ReadingColor::Accent)
                }
                "candidate_preedit_underline_width" => {
                    if let Some(x) = v.trim().parse::<f32>().ok().filter(|x| x.is_finite()) {
                        o.candidate_preedit_underline_width =
                            (x * 100.0).round().clamp(25.0, 400.0) as u16;
                    }
                }
                "candidate_page_indicator_position" => {
                    o.candidate_page_indicator_position =
                        PageIndicatorPosition::from_id(v).unwrap_or_default()
                }
                "candidate_page_indicator_style" => {
                    o.candidate_page_indicator_style =
                        PageIndicatorStyle::from_id(v).unwrap_or_default()
                }
                "candidate_text_shadow" => {
                    if let Some(x) = v.trim().parse::<f32>().ok().filter(|x| x.is_finite()) {
                        o.candidate_text_shadow = (x * 100.0).round().clamp(0.0, 200.0) as u16;
                    }
                }
                "candidate_text_outline_width" => {
                    if let Some(x) = v.trim().parse::<f32>().ok().filter(|x| x.is_finite()) {
                        o.candidate_text_outline_width = (x * 10.0).round().clamp(0.0, 30.0) as u16;
                    }
                }
                "candidate_background_blur" => o.candidate_background_blur = on,
                "candidate_background_image_fit" => {
                    o.candidate_background_image_fit =
                        BackgroundImageFit::from_id(v).unwrap_or_default()
                }
                "candidate_background_image_opacity" => {
                    if let Some(x) = v.trim().parse::<f32>().ok().filter(|x| x.is_finite()) {
                        o.candidate_background_image_opacity =
                            (x * 100.0).round().clamp(0.0, 100.0) as u16;
                    }
                }
                "candidate_page_size" => {
                    if let Ok(x) = v.trim().parse::<i64>() {
                        o.candidate_page_size = x.clamp(1, 9) as u8;
                    }
                }
                "candidate_max_width" => {
                    if let Ok(x) = v.trim().parse::<i64>() {
                        o.candidate_max_width = if x <= 0 { 0 } else { x.clamp(200, 2000) as u16 };
                    }
                }
                "candidate_columns" => {
                    if let Ok(x) = v.trim().parse::<i64>() {
                        o.candidate_columns = x.clamp(1, 4) as u8;
                    }
                }
                "candidate_scrollbar_show" => o.candidate_scrollbar_show = on,
                "candidate_scrollbar_width" => {
                    if let Some(x) = v.trim().parse::<f32>().ok().filter(|x| x.is_finite()) {
                        o.candidate_scrollbar_width = (x * 10.0).round().clamp(10.0, 120.0) as u16;
                    }
                }
                "update_check" => o.update_check = on,
                "dates" => o.dates = on,
                "emoji" => o.emoji = on,
                "calculator" => o.calculator = on,
                "undo_commit" => o.undo_commit = on,
                "private_fields" => o.private_fields = on,
                "english_words" => o.english_words = on,
                "english_katakana" => o.english_katakana = on,
                "shift_one_word" => o.shift_one_word = on,
                "auto_low_load" => o.auto_low_load = on,
                "numpad_direct" => o.numpad_direct = on,
                _ => {}
            }
        }
        if !selection_radius_seen {
            // Settings written before the selection radius had its own key
            // (and theme files exported then) do not contain it. Keep the
            // look they had: the radius followed the window radius, capped
            // at the old fixed 5.0. In tenths: min(50, radius * 25 / 4).
            o.candidate_selection_corner_radius =
                (o.candidate_corner_radius as u16 * 25 / 4).min(50);
        }
        o
    }

    /// Serializes in the format [`Options::parse`] reads.
    pub fn to_text(&self) -> String {
        let b = |v: bool| if v { "on" } else { "off" };
        format!(
            "# Sweet IME settings (applied when the IME is next activated)
             live_conversion = {}
             live_debounce_ms = {}
             auto_commit_punctuation = {}
             auto_commit_symbols = {}
             suggestions = {}
             halfwidth_space = {}
             halfwidth_symbols = {}
             stepwise_transliteration = {}
             punctuation_style = {}
             always_show_suggestions = {}
             simeji_cloud = {}
             google_cloud = {}
             show_typed_input = {}
             typed_input_style = {}
             neural = {}
             learning = {}
             private_mode = {}
             mode_indicator = {}
             mode_icon_style = {}
             app_icon_style = {}
             theme = {}
             window_fade = {}
             animation_speed = {}
             gaming_mode = {}
             candidate_corner_radius = {}
             candidate_selection_corner_radius = {}
             candidate_row_gap = {}
             candidate_separator = {}
             candidate_segment_preview = {}
             candidate_number_label_style = {}
             candidate_font_weight = {}
             candidate_accent_bar = {}
             candidate_accent_bar_width = {}
             candidate_reading_size = {}
             candidate_reading_color = {}
             candidate_border_width = {}
             candidate_shadow = {}
             candidate_gaming_border_width = {}
             candidate_highlight_slide = {}
             candidate_rainbow_speed = {}
             candidate_appearance_animation = {}
             candidate_background_gradient = {}
             candidate_background_gradient_color = #{}
             candidate_background_gradient_direction = {}
             candidate_selection_gradient = {}
             candidate_selection_gradient_color = #{}
             candidate_selection_gradient_direction = {}
             candidate_gaming_direction = {}
             candidate_gaming_custom_colors = {}
             candidate_gaming_color_1 = #{}
             candidate_gaming_color_2 = #{}
             candidate_gaming_color_3 = #{}
             candidate_gaming_color_4 = #{}
             candidate_supplement_show = {}
             candidate_supplement_size = {}
             candidate_supplement_color = {}
             candidate_preedit_underline_color = {}
             candidate_preedit_underline_width = {}
             candidate_page_indicator_position = {}
             candidate_page_indicator_style = {}
             candidate_text_shadow = {}
             candidate_text_outline_width = {}
             candidate_background_blur = {}
             candidate_background_image_fit = {}
             candidate_background_image_opacity = {}
             candidate_page_size = {}
             candidate_max_width = {}
             candidate_columns = {}
             candidate_scrollbar_show = {}
             candidate_scrollbar_width = {}
             update_check = {}
             dates = {}
             emoji = {}
             calculator = {}
             undo_commit = {}
             private_fields = {}
             english_words = {}
             english_katakana = {}
             shift_one_word = {}
             auto_low_load = {}
             numpad_direct = {}
",
            b(self.live_conversion),
            self.live_debounce_ms.min(MAX_LIVE_DEBOUNCE_MS),
            b(self.auto_commit_punctuation),
            self.auto_commit_symbols.to_text(),
            b(self.suggestions),
            b(self.halfwidth_space),
            b(self.halfwidth_symbols),
            b(self.stepwise_transliteration),
            self.punctuation_style.id(),
            b(self.always_show_suggestions),
            b(self.simeji_cloud),
            b(self.google_cloud),
            b(self.show_typed_input),
            self.typed_input_style.id(),
            b(self.neural),
            b(self.learning),
            b(self.private_mode),
            b(self.mode_indicator),
            self.mode_icon_style.id(),
            self.app_icon_style.id(),
            self.theme.id(),
            b(self.window_fade),
            self.animation_speed.id(),
            b(self.gaming_mode),
            self.candidate_corner_radius,
            self.candidate_selection_corner_radius as f32 / 10.0,
            self.candidate_row_gap as f32 / 10.0,
            b(self.candidate_separator),
            b(self.candidate_segment_preview),
            self.candidate_number_label_style.id(),
            self.candidate_font_weight.id(),
            b(self.candidate_accent_bar),
            self.candidate_accent_bar_width as f32 / 10.0,
            self.candidate_reading_size as f32 / 100.0,
            self.candidate_reading_color.id(),
            self.candidate_border_width as f32 / 10.0,
            self.candidate_shadow as f32 / 100.0,
            self.candidate_gaming_border_width as f32 / 10.0,
            b(self.candidate_highlight_slide),
            self.candidate_rainbow_speed as f32 / 100.0,
            self.candidate_appearance_animation.id(),
            b(self.candidate_background_gradient),
            crate::theme::fmt_hex(self.candidate_background_gradient_color),
            self.candidate_background_gradient_direction.id(),
            b(self.candidate_selection_gradient),
            crate::theme::fmt_hex(self.candidate_selection_gradient_color),
            self.candidate_selection_gradient_direction.id(),
            self.candidate_gaming_direction.id(),
            b(self.candidate_gaming_custom_colors),
            crate::theme::fmt_hex(self.candidate_gaming_colors[0]),
            crate::theme::fmt_hex(self.candidate_gaming_colors[1]),
            crate::theme::fmt_hex(self.candidate_gaming_colors[2]),
            crate::theme::fmt_hex(self.candidate_gaming_colors[3]),
            b(self.candidate_supplement_show),
            self.candidate_supplement_size as f32 / 100.0,
            self.candidate_supplement_color.id(),
            self.candidate_preedit_underline_color.id(),
            self.candidate_preedit_underline_width as f32 / 100.0,
            self.candidate_page_indicator_position.id(),
            self.candidate_page_indicator_style.id(),
            self.candidate_text_shadow as f32 / 100.0,
            self.candidate_text_outline_width as f32 / 10.0,
            b(self.candidate_background_blur),
            self.candidate_background_image_fit.id(),
            self.candidate_background_image_opacity as f32 / 100.0,
            self.candidate_page_size.clamp(1, 9),
            self.normalized_candidate_max_width(),
            self.candidate_columns.clamp(1, 4),
            b(self.candidate_scrollbar_show),
            self.candidate_scrollbar_width as f32 / 10.0,
            b(self.update_check),
            b(self.dates),
            b(self.emoji),
            b(self.calculator),
            b(self.undo_commit),
            b(self.private_fields),
            b(self.english_words),
            b(self.english_katakana),
            b(self.shift_one_word),
            b(self.auto_low_load),
            b(self.numpad_direct),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{Options, TypedInputStyle};

    #[test]
    fn parse_options() {
        let o = Options::parse(
            "# comment\nlive_conversion = off\n suggestions=1 # trailing\nunknown = 3\n",
        );
        assert_eq!(
            o,
            Options {
                live_conversion: false,
                ..Options::default()
            }
        );
        assert_eq!(Options::parse(""), Options::default());
        let o = Options {
            live_conversion: false,
            live_debounce_ms: 140,
            auto_commit_punctuation: true,
            auto_commit_symbols: super::AutoCommitSymbols::NONE
                .with(super::AutoCommitSymbol::Period)
                .with(super::AutoCommitSymbol::CloseCorner)
                .with(super::AutoCommitSymbol::Question),
            suggestions: true,
            always_show_suggestions: true,
            halfwidth_space: true,
            halfwidth_symbols: true,
            stepwise_transliteration: true,
            punctuation_style: super::PunctuationStyle::JapanesePeriod,
            simeji_cloud: true,
            google_cloud: true,
            show_typed_input: true,
            typed_input_style: TypedInputStyle::Reading,
            neural: false,
            learning: true,
            private_mode: false,
            mode_indicator: false,
            mode_icon_style: super::ModeIconStyle::Badge,
            app_icon_style: super::AppIconStyle::Mint,
            theme: crate::Theme::Sakura,
            window_fade: false,
            animation_speed: super::AnimationSpeed::Slow,
            gaming_mode: true,
            candidate_corner_radius: 12,
            candidate_selection_corner_radius: 123,
            candidate_row_gap: 45,
            candidate_separator: true,
            candidate_segment_preview: true,
            candidate_number_label_style: super::CandidateNumberLabelStyle::Bracket,
            candidate_font_weight: super::CandidateFontWeight::Bold,
            candidate_accent_bar: false,
            candidate_accent_bar_width: 45,
            candidate_reading_size: 150,
            candidate_reading_color: super::ReadingColor::Accent,
            candidate_border_width: 20,
            candidate_shadow: 50,
            candidate_gaming_border_width: 25,
            candidate_highlight_slide: false,
            candidate_rainbow_speed: 250,
            candidate_appearance_animation: super::AppearanceAnimation::Grow,
            candidate_background_gradient: true,
            candidate_background_gradient_color: [0x11, 0x22, 0x33],
            candidate_background_gradient_direction: super::GradientDirection::Horizontal,
            candidate_selection_gradient: true,
            candidate_selection_gradient_color: [0x44, 0x55, 0x66],
            candidate_selection_gradient_direction: super::GradientDirection::Diagonal,
            candidate_gaming_direction: super::GradientDirection::Vertical,
            candidate_gaming_custom_colors: true,
            candidate_gaming_colors: [[1, 2, 3], [4, 5, 6], [7, 8, 9], [10, 11, 12]],
            candidate_supplement_show: false,
            candidate_supplement_size: 150,
            candidate_supplement_color: super::ReadingColor::Accent,
            candidate_preedit_underline_color: super::ReadingColor::Text,
            candidate_preedit_underline_width: 250,
            candidate_page_indicator_position: super::PageIndicatorPosition::TopLeft,
            candidate_page_indicator_style: super::PageIndicatorStyle::Count,
            candidate_text_shadow: 120,
            candidate_text_outline_width: 15,
            candidate_background_blur: false,
            candidate_background_image_fit: super::BackgroundImageFit::Contain,
            candidate_background_image_opacity: 60,
            candidate_page_size: 5,
            candidate_max_width: 800,
            candidate_columns: 3,
            candidate_scrollbar_show: true,
            candidate_scrollbar_width: 80,
            update_check: false,
            dates: false,
            emoji: true,
            calculator: false,
            undo_commit: false,
            private_fields: false,
            english_words: true,
            english_katakana: false,
            shift_one_word: false,
            auto_low_load: false,
            numpad_direct: true,
        };
        assert_eq!(Options::parse(&o.to_text()), o);
        assert_eq!(Options::parse("live_debounce_ms = 0").live_debounce_ms, 0);
        assert_eq!(
            Options::parse("live_debounce_ms = 9999").live_debounce_ms,
            super::MAX_LIVE_DEBOUNCE_MS
        );
        assert_eq!(
            Options::parse("live_debounce_ms = invalid").live_debounce_ms,
            super::DEFAULT_LIVE_DEBOUNCE_MS
        );
        assert_eq!(
            Options::parse("theme = midnight").theme,
            crate::Theme::Midnight
        );
        assert_eq!(
            Options::parse("theme = unknown").theme,
            crate::Theme::Default
        );
        assert!(Options::parse("private_mode = on").private_mode);
        assert_eq!(
            Options::parse("candidate_corner_radius = 99").candidate_corner_radius,
            16
        );
        assert_eq!(
            Options::parse("candidate_corner_radius = -1").candidate_corner_radius,
            8
        );
        assert_eq!(
            Options::parse("candidate_selection_corner_radius = 99")
                .candidate_selection_corner_radius,
            160
        );
        assert_eq!(
            Options::parse("candidate_selection_corner_radius = -1")
                .candidate_selection_corner_radius,
            0
        );
        // Without the selection key, the radius is derived from the window
        // radius so existing settings keep their look.
        assert_eq!(Options::parse("").candidate_selection_corner_radius, 50);
        assert_eq!(
            Options::parse("candidate_corner_radius = 0").candidate_selection_corner_radius,
            0
        );
        assert_eq!(
            Options::parse("candidate_corner_radius = 4").candidate_selection_corner_radius,
            25
        );
        // An explicit selection value wins over the derivation.
        assert_eq!(
            Options::parse("candidate_corner_radius = 0\ncandidate_selection_corner_radius = 8")
                .candidate_selection_corner_radius,
            80
        );
        // Without the row gap key, the gap stays at the long-standing 2.0.
        assert_eq!(Options::parse("").candidate_row_gap, 20);
        assert_eq!(
            Options::parse("candidate_row_gap = 4.5").candidate_row_gap,
            45
        );
        assert_eq!(
            Options::parse("candidate_row_gap = 99").candidate_row_gap,
            160
        );
        assert_eq!(
            Options::parse("candidate_row_gap = -1").candidate_row_gap,
            0
        );
        assert!(!Options::parse("").candidate_separator);
        assert!(!Options::parse("").candidate_segment_preview);
        assert_eq!(
            Options::parse("").candidate_number_label_style,
            super::CandidateNumberLabelStyle::Current
        );
        assert_eq!(
            Options::parse("candidate_number_label_style = circled").candidate_number_label_style,
            super::CandidateNumberLabelStyle::Circled
        );
        assert_eq!(
            Options::parse("candidate_number_label_style = bogus").candidate_number_label_style,
            super::CandidateNumberLabelStyle::Current
        );
        assert_eq!(
            Options::parse("").candidate_font_weight,
            super::CandidateFontWeight::Current
        );
        assert_eq!(
            Options::parse("candidate_font_weight = bold")
                .candidate_font_weight
                .pango_weight(),
            700
        );
        assert_eq!(
            Options::parse("candidate_font_weight = bogus").candidate_font_weight,
            super::CandidateFontWeight::Current
        );
        assert!(Options::parse("").candidate_accent_bar);
        assert!(!Options::parse("candidate_accent_bar = off").candidate_accent_bar);
        assert_eq!(Options::parse("").candidate_accent_bar_width, 30);
        assert_eq!(
            Options::parse("candidate_accent_bar_width = 99").candidate_accent_bar_width,
            80
        );
        assert_eq!(
            Options::parse("candidate_accent_bar_width = 0").candidate_accent_bar_width,
            10
        );
        assert_eq!(Options::parse("").candidate_reading_size, 100);
        assert_eq!(
            Options::parse("candidate_reading_size = 1.5").candidate_reading_size,
            150
        );
        assert_eq!(
            Options::parse("candidate_reading_size = 99").candidate_reading_size,
            200
        );
        assert_eq!(
            Options::parse("candidate_reading_size = 0").candidate_reading_size,
            50
        );
        assert_eq!(
            Options::parse("").candidate_reading_color,
            super::ReadingColor::Text
        );
        assert_eq!(
            Options::parse("candidate_reading_color = bogus").candidate_reading_color,
            super::ReadingColor::Text
        );
        assert!(Options::parse("candidate_separator = true").candidate_separator);
        assert!(!Options::parse("candidate_separator = false").candidate_separator);
        assert_eq!(
            Options::parse("candidate_border_width = 0").candidate_border_width,
            5
        );
        assert_eq!(Options::parse("candidate_shadow = -1").candidate_shadow, 0);
        assert_eq!(
            Options::parse("candidate_gaming_border_width = 0").candidate_gaming_border_width,
            5
        );
        // #195 M2/M3 defaults keep the current look.
        let d = Options::parse("");
        assert!(d.candidate_highlight_slide);
        assert_eq!(d.candidate_rainbow_speed, 100);
        assert_eq!(
            d.candidate_appearance_animation,
            super::AppearanceAnimation::Fade
        );
        assert!(!d.candidate_background_gradient);
        assert_eq!(d.candidate_background_gradient_color, [0x3a, 0x3a, 0x52]);
        assert_eq!(
            d.candidate_gaming_direction,
            super::GradientDirection::Diagonal
        );
        assert_eq!(
            d.candidate_gaming_colors,
            [[255, 0, 0], [255, 255, 0], [0, 255, 0], [0, 0, 255]]
        );
        assert!(d.candidate_supplement_show);
        assert_eq!(d.candidate_supplement_color, super::ReadingColor::Sub);
        assert_eq!(
            d.candidate_preedit_underline_color,
            super::ReadingColor::Accent
        );
        assert_eq!(
            d.candidate_page_indicator_position,
            super::PageIndicatorPosition::BottomRight
        );
        assert_eq!(
            d.candidate_page_indicator_style,
            super::PageIndicatorStyle::Current
        );
        assert_eq!(d.candidate_text_shadow, 0);
        assert_eq!(d.candidate_text_outline_width, 0);
        assert!(d.candidate_background_blur);
        assert_eq!(
            d.candidate_background_image_fit,
            super::BackgroundImageFit::Cover
        );
        assert_eq!(d.candidate_background_image_opacity, 100);
        assert_eq!(d.candidate_page_size, 9);
        assert_eq!(d.candidate_max_width, 0);
        assert_eq!(d.candidate_columns, 1);
        assert!(!d.candidate_scrollbar_show);
        assert_eq!(d.candidate_scrollbar_width, 40);
        // Clamps and bogus values fall back to each field's own default.
        assert_eq!(
            Options::parse("candidate_rainbow_speed = 99").candidate_rainbow_speed,
            300
        );
        assert_eq!(
            Options::parse("candidate_rainbow_speed = -1").candidate_rainbow_speed,
            0
        );
        assert_eq!(
            Options::parse("candidate_background_gradient_color = #112233 # comment")
                .candidate_background_gradient_color,
            [0x11, 0x22, 0x33]
        );
        assert_eq!(
            Options::parse("candidate_gaming_color_2 = bogus").candidate_gaming_colors[1],
            [255, 255, 0]
        );
        assert_eq!(
            Options::parse("candidate_gaming_direction = bogus").candidate_gaming_direction,
            super::GradientDirection::Diagonal
        );
        assert_eq!(
            Options::parse("candidate_supplement_color = bogus").candidate_supplement_color,
            super::ReadingColor::Sub
        );
        assert_eq!(
            Options::parse("candidate_preedit_underline_width = 99")
                .candidate_preedit_underline_width,
            400
        );
        assert_eq!(
            Options::parse("candidate_page_indicator_position = hidden")
                .candidate_page_indicator_position,
            super::PageIndicatorPosition::Hidden
        );
        assert_eq!(
            Options::parse("candidate_text_outline_width = 99").candidate_text_outline_width,
            30
        );
        assert_eq!(
            Options::parse("candidate_background_image_opacity = 2")
                .candidate_background_image_opacity,
            100
        );
        assert_eq!(
            Options::parse("candidate_page_size = 0").candidate_page_size,
            1
        );
        assert_eq!(
            Options::parse("candidate_page_size = 99").candidate_page_size,
            9
        );
        assert_eq!(
            Options::parse("candidate_max_width = 100").candidate_max_width,
            200
        );
        assert_eq!(
            Options::parse("candidate_max_width = -5").candidate_max_width,
            0
        );
        assert_eq!(
            Options::parse("candidate_max_width = 9999").candidate_max_width,
            2000
        );
        assert_eq!(Options::parse("candidate_columns = 9").candidate_columns, 4);
        assert_eq!(
            Options::parse("candidate_scrollbar_width = 0").candidate_scrollbar_width,
            10
        );
        assert!(!Options::parse("private_mode = off").private_mode);
        assert!(!Options::parse("").auto_commit_punctuation);
        assert_eq!(
            Options::parse("").auto_commit_symbols,
            super::AutoCommitSymbols::DEFAULT
        );
        assert_eq!(
            Options::parse("auto_commit_symbols = none").auto_commit_symbols,
            super::AutoCommitSymbols::NONE
        );
        assert_eq!(
            Options::parse("auto_commit_symbols = 。」？").auto_commit_symbols,
            super::AutoCommitSymbols::NONE
                .with(super::AutoCommitSymbol::Period)
                .with(super::AutoCommitSymbol::CloseCorner)
                .with(super::AutoCommitSymbol::Question)
        );
        assert_eq!(
            Options::parse("auto_commit_symbols = bogus").auto_commit_symbols,
            super::AutoCommitSymbols::DEFAULT
        );
    }

    #[test]
    fn icon_styles_default_to_the_current_icons() {
        use super::{AppIconStyle, ModeIconStyle};
        let o = Options::parse("");
        assert_eq!(o.mode_icon_style, ModeIconStyle::Current);
        assert_eq!(o.app_icon_style, AppIconStyle::Default);
        let o = Options::parse("mode_icon_style = bogus\napp_icon_style = bogus");
        assert_eq!(o.mode_icon_style, ModeIconStyle::Current);
        assert_eq!(o.app_icon_style, AppIconStyle::Default);
        for style in ModeIconStyle::ALL {
            let o = Options::parse(&format!("mode_icon_style = {}", style.id()));
            assert_eq!(o.mode_icon_style, style);
            assert_eq!(Options::parse(&o.to_text()).mode_icon_style, style);
        }
        for style in AppIconStyle::ALL {
            let o = Options::parse(&format!("app_icon_style = {}", style.id()));
            assert_eq!(o.app_icon_style, style);
            assert_eq!(Options::parse(&o.to_text()).app_icon_style, style);
        }
    }
}
