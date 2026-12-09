use crate::lucide_icons as lucide;
use sweet_engine::theme::{AcrylicBlur, MIN_BG_ALPHA, Rgb};
use sweet_engine::{Theme, UserTheme};
use sweet_ui::eframe::egui::{self, Color32, CornerRadius, FontId, Pos2, Stroke, Ui, Vec2, pos2};

/// Window backdrop material chosen to match the candidate window.
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum BackdropMode {
    CustomBlur(AcrylicBlur),
    PlainTransparent,
    Opaque,
}

/// Icon identifier for each settings sidebar page.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum NavIcon {
    Input,
    Keys,
    Romaji,
    Apps,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    Theme,
    Neural,
    Learning,
    Dictionary,
    About,
}

impl NavIcon {
    /// The Lucide icon drawn for the page.
    fn glyph(self) -> &'static str {
        match self {
            NavIcon::Input => lucide::KEYBOARD,
            NavIcon::Keys => lucide::KEY_ROUND,
            NavIcon::Romaji => lucide::LANGUAGES,
            NavIcon::Apps => lucide::LAYOUT_GRID,
            NavIcon::Theme => lucide::PALETTE,
            NavIcon::Neural => lucide::SPARKLES,
            NavIcon::Learning => lucide::BOOK_OPEN,
            NavIcon::Dictionary => lucide::BOOK_MARKED,
            NavIcon::About => lucide::INFO,
        }
    }
}

pub(super) struct Appearance {
    #[cfg_attr(not(test), allow(dead_code))]
    pub background: Color32,
    #[cfg_attr(not(test), allow(dead_code))]
    pub border: Color32,
    pub panel_fill: Color32,
    pub sidebar_fill: Color32,
    pub hairline: Color32,
    pub clear_color: [f32; 4],
    accent: Color32,
    selected: Color32,
    hover_fill: Color32,
}

pub(super) fn system_light(ui: &Ui) -> bool {
    let ctx = ui.ctx();
    ctx.system_theme().unwrap_or_else(|| ctx.theme()) == egui::Theme::Light
}

/// Mirrors `candidate_window::palette()` so settings transparency and blur match the popup.
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub(super) fn desired_backdrop(theme: Theme, user_theme: &UserTheme) -> BackdropMode {
    match theme {
        Theme::Custom if user_theme.bg_alpha < 0.995 && user_theme.acrylic => {
            BackdropMode::CustomBlur(user_theme.acrylic_blur)
        }
        Theme::Custom if user_theme.bg_alpha < 0.995 => BackdropMode::PlainTransparent,
        _ => BackdropMode::Opaque,
    }
}

/// Whether the window itself must be transparent. Windows also places a DWM
/// backdrop behind it; Linux leaves any blur to the compositor, so the custom
/// theme's opacity alone decides.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn window_translucent(theme: Theme, user_theme: &UserTheme) -> bool {
    !matches!(desired_backdrop(theme, user_theme), BackdropMode::Opaque)
}

#[cfg(test)]
pub(super) fn apply(ui: &mut Ui, theme: Theme, user_theme: &UserTheme) -> Appearance {
    apply_with_backdrop(ui, theme, user_theme, BackdropMode::Opaque)
}

/// Applies the theme palette adjusted for `backdrop` (preserving opaque popup surfaces).
pub(super) fn apply_with_backdrop(
    ui: &mut Ui,
    theme: Theme,
    user_theme: &UserTheme,
    backdrop: BackdropMode,
) -> Appearance {
    let colors = if theme == Theme::Custom {
        user_theme.colors()
    } else {
        theme.colors(system_light(ui))
    };
    let background = color(colors.bg);
    let text = color(colors.text);
    let border = color(colors.border);
    let accent = colors
        .accent
        .map(color)
        .unwrap_or_else(|| system_accent(colors.dark));
    let selected = background.lerp_to_gamma(color(colors.hover), colors.hover_alpha);
    let sidebar = background.lerp_to_gamma(text, 0.035);
    let surface = background.lerp_to_gamma(Color32::WHITE, if colors.dark { 0.045 } else { 0.8 });

    let a = (user_theme.bg_alpha + 0.10).clamp(MIN_BG_ALPHA, 1.0);
    let (panel_fill, sidebar_fill, card_fill, hairline, clear_color, selected_fill, hover_fill) =
        match backdrop {
            BackdropMode::CustomBlur(_) | BackdropMode::PlainTransparent => {
                let side_tint =
                    background.lerp_to_gamma(Color32::BLACK, if colors.dark { 0.10 } else { 0.03 });
                let card = if colors.dark {
                    with_alpha(
                        surface.lerp_to_gamma(Color32::WHITE, 0.03),
                        (a * 0.55 + 0.16).clamp(0.30, 0.72),
                    )
                } else {
                    with_alpha(Color32::WHITE, (a * 0.5 + 0.35).clamp(0.45, 0.85))
                };
                let line = with_alpha(border, if colors.dark { 0.72 } else { 0.65 });
                let hover_rgb = color(colors.hover);
                let sel = with_alpha(hover_rgb, colors.hover_alpha);
                let hover = with_alpha(hover_rgb, (colors.hover_alpha * 0.45).clamp(0.06, 0.28));
                (
                    with_alpha(background, a),
                    with_alpha(side_tint, (a + 0.06).clamp(0.35, 0.96)),
                    card,
                    line,
                    [0.0, 0.0, 0.0, 0.0],
                    sel,
                    hover,
                )
            }
            BackdropMode::Opaque => {
                let hover = if colors.dark {
                    Color32::from_rgba_unmultiplied(255, 255, 255, 11)
                } else {
                    Color32::from_rgba_unmultiplied(0, 0, 0, 9)
                };
                (
                    background,
                    sidebar,
                    surface,
                    border,
                    background.to_normalized_gamma_f32(),
                    selected,
                    hover,
                )
            }
        };

    let style = ui.style_mut();
    // Reserve dedicated space for scrollbars so they never cover right-aligned buttons.
    style.spacing.scroll = egui::style::ScrollStyle::solid();
    for (role, size) in [
        (egui::TextStyle::Body, 16.0),
        (egui::TextStyle::Button, 16.0),
        (egui::TextStyle::Small, 14.0),
    ] {
        style
            .text_styles
            .insert(role, egui::FontId::proportional(size));
    }

    let visuals = &mut style.visuals;
    *visuals = if colors.dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    visuals.panel_fill = panel_fill;
    // Keep popup menus and dropdowns opaque so overlaid text stays readable.
    visuals.window_fill = surface;
    visuals.window_stroke = Stroke::new(1.0, border);
    sweet_ui::apply_shapes(visuals);
    visuals.faint_bg_color = card_fill;
    visuals.extreme_bg_color = background;
    visuals.weak_text_color = Some(color(colors.sub).lerp_to_gamma(text, 0.35));
    visuals.slider_trailing_fill = true;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, hairline);

    // Keep interactive buttons and slider tracks clearly distinct from card surfaces.
    let track = surface.lerp_to_gamma(text, if colors.dark { 0.18 } else { 0.14 });
    let (button_bg, button_border) = if backdrop == BackdropMode::Opaque {
        (
            surface.lerp_to_gamma(text, if colors.dark { 0.09 } else { 0.06 }),
            border.lerp_to_gamma(text, if colors.dark { 0.24 } else { 0.20 }),
        )
    } else {
        (
            with_alpha(surface, (a * 0.5 + 0.25).clamp(0.35, 0.80)),
            with_alpha(border, 0.85),
        )
    };
    visuals.widgets.inactive.bg_fill = track;
    visuals.widgets.inactive.weak_bg_fill = button_bg;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, button_border);
    visuals.widgets.hovered.bg_fill = selected;
    visuals.widgets.hovered.weak_bg_fill = selected;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, accent);
    let active_bg = surface.lerp_to_gamma(accent, if colors.dark { 0.28 } else { 0.20 });
    visuals.widgets.active.bg_fill = active_bg;
    visuals.widgets.active.weak_bg_fill = active_bg;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, accent);
    let open_bg = if backdrop == BackdropMode::Opaque {
        selected
    } else {
        selected_fill
    };
    visuals.widgets.open.bg_fill = open_bg;
    visuals.widgets.open.weak_bg_fill = open_bg;
    visuals.widgets.open.bg_stroke = Stroke::new(1.0, accent);
    for widget in [
        &mut visuals.widgets.noninteractive,
        &mut visuals.widgets.inactive,
        &mut visuals.widgets.hovered,
        &mut visuals.widgets.active,
        &mut visuals.widgets.open,
    ] {
        widget.fg_stroke.color = text;
    }
    visuals.selection.bg_fill = accent;
    visuals.selection.stroke.color = sweet_ui::contrasting_ink(accent);
    // Links in the accent color, adjusted to stay readable on the page.
    visuals.hyperlink_color = if colors.dark {
        accent.lerp_to_gamma(Color32::WHITE, 0.35)
    } else {
        accent.lerp_to_gamma(Color32::BLACK, 0.3)
    };

    Appearance {
        background,
        border,
        panel_fill,
        sidebar_fill,
        hairline,
        clear_color,
        accent,
        selected: selected_fill,
        hover_fill,
    }
}

impl Appearance {
    /// Draws a sidebar navigation row with an inline vector icon and subtle hover pill.
    /// `compact` runs from 0 (wide) to 1 (icons only) as the sidebar narrows: a
    /// compact row shows the icon alone and names the page in a tooltip.
    pub fn navigation_item(
        &self,
        ui: &mut Ui,
        icon: NavIcon,
        label: &str,
        selected: bool,
        compact: f32,
    ) -> egui::Response {
        let desired = Vec2::new(ui.available_width(), NAV_ROW_HEIGHT);
        let (rect, response) = ui.allocate_exact_size(desired, egui::Sense::click());
        response.widget_info(|| {
            egui::WidgetInfo::selected(egui::Role::Button, ui.is_enabled(), selected, label)
        });
        let fill = if selected {
            self.selected
        } else if response.hovered() {
            self.hover_fill
        } else {
            Color32::TRANSPARENT
        };
        if fill != Color32::TRANSPARENT {
            ui.painter().rect_filled(
                rect,
                CornerRadius::same(sweet_ui::metrics::RADIUS_CONTROL),
                fill,
            );
        }
        if response.has_focus() {
            ui.painter().rect_stroke(
                rect.shrink(1.0),
                CornerRadius::same(sweet_ui::metrics::RADIUS_CONTROL),
                egui::Stroke::new(2.0, self.accent),
                egui::StrokeKind::Inside,
            );
        }

        let visuals = ui.visuals();
        let icon_color = if selected {
            self.accent
        } else {
            visuals.weak_text_color()
        };
        paint_nav_icon(
            ui.painter(),
            pos2(rect.left() + NAV_ICON_COLUMN / 2.0, rect.center().y),
            icon.glyph(),
            icon_color,
        );

        let text_color = if selected {
            visuals.strong_text_color()
        } else {
            visuals.text_color()
        };
        // The label fades out as the sidebar narrows, cut off at the row's edge.
        let shown = 1.0 - compact;
        if shown > 0.0 {
            let text_color = text_color.gamma_multiply(shown);
            let galley = ui.painter().layout_no_wrap(
                label.to_owned(),
                FontId::proportional(15.0),
                text_color,
            );
            let text_pos = pos2(rect.left() + 40.0, rect.center().y - galley.size().y * 0.5);
            ui.painter()
                .with_clip_rect(rect.intersect(ui.clip_rect()))
                .galley(text_pos, galley, text_color);
        }
        if compact >= 0.5 {
            side_tooltip(ui, response, label)
        } else {
            response
        }
    }

    /// The button above the navigation that shows or hides its labels:
    /// three lines in the icon column, with the rows' hover pill.
    pub fn navigation_toggle(&self, ui: &mut Ui, compact: f32) -> egui::Response {
        let desired = Vec2::new(NAV_ICON_COLUMN, NAV_ROW_HEIGHT);
        let (rect, response) = ui.allocate_exact_size(desired, egui::Sense::click());
        let label = if compact >= 0.5 {
            "サイドバーを広げる"
        } else {
            "サイドバーを狭くする"
        };
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
        // A square around the icon, like other icon buttons. The row can be
        // narrower than the icon column, so center both on the icon.
        let icon_center = pos2(rect.left() + NAV_ICON_COLUMN / 2.0, rect.center().y);
        let rect = egui::Rect::from_center_size(icon_center, Vec2::splat(NAV_ROW_HEIGHT));
        if response.hovered() {
            ui.painter().rect_filled(
                rect,
                CornerRadius::same(sweet_ui::metrics::RADIUS_CONTROL),
                self.hover_fill,
            );
        }
        if response.has_focus() {
            ui.painter().rect_stroke(
                rect.shrink(1.0),
                CornerRadius::same(sweet_ui::metrics::RADIUS_CONTROL),
                egui::Stroke::new(2.0, self.accent),
                egui::StrokeKind::Inside,
            );
        }
        paint_nav_icon(
            ui.painter(),
            icon_center,
            lucide::MENU,
            ui.visuals().weak_text_color(),
        );
        // Beside the icon when narrow; below it when the app name is beside it.
        if compact >= 0.5 {
            side_tooltip(ui, response, label)
        } else {
            tooltip(ui, response, label)
        }
    }

    /// Paints the active sidebar accent bar, sliding smoothly between pages along Y.
    pub fn paint_nav_indicator(&self, ui: &Ui, left_x: f32, target_center_y: f32) {
        let init_key = egui::Id::unique("sweet_nav_indicator_init");
        let initialized = ui
            .ctx()
            .data(|d| d.get_temp::<bool>(init_key).unwrap_or(false));
        let anim_time = if initialized {
            ui.style().animation_time
        } else {
            ui.ctx().data_mut(|d| d.insert_temp(init_key, true));
            0.0
        };
        let origin_y = ui.min_rect().top();
        let anim_rel_y = ui.ctx().animate_value_with_time(
            egui::Id::unique("sweet_nav_indicator_y"),
            target_center_y - origin_y,
            anim_time,
        );
        let marker = egui::Rect::from_center_size(
            pos2(left_x + 4.5, origin_y + anim_rel_y),
            Vec2::new(3.0, 16.0),
        );
        ui.painter()
            .rect_filled(marker, CornerRadius::same(2), self.accent);
    }
}

/// Height of a sidebar row.
const NAV_ROW_HEIGHT: f32 = 34.0;

/// A tooltip in the page's colors. Popups use the context's style, so the
/// page's text color and opaque surface are carried over to it.
pub fn tooltip(
    ui: &Ui,
    response: egui::Response,
    text: impl Into<egui::WidgetText>,
) -> egui::Response {
    show_tooltip(ui, &response, text.into(), None);
    response
}

/// [`tooltip`] to the right of a sidebar row, clear of the rows below it.
fn side_tooltip(ui: &Ui, response: egui::Response, text: &str) -> egui::Response {
    show_tooltip(ui, &response, text.into(), Some(egui::RectAlign::RIGHT));
    response
}

fn show_tooltip(
    ui: &Ui,
    response: &egui::Response,
    text: egui::WidgetText,
    align: Option<egui::RectAlign>,
) {
    let style = ui.style().clone();
    let mut tip = egui::Tooltip::for_enabled(response);
    tip.popup = tip.popup.style(egui::style::StyleModifier::from(
        move |s: &mut egui::Style| {
            *s = (*style).clone();
        },
    ));
    if let Some(align) = align {
        tip.popup = tip.popup.align(align).gap(sweet_ui::metrics::S);
    }
    tip.show(|ui| ui.label(text));
}
/// Width of the column the navigation icons are centered in.
pub const NAV_ICON_COLUMN: f32 = 42.0;
/// Size of the navigation icons: Lucide's 24-unit grid drawn 20 points wide.
const NAV_ICON_SIZE: f32 = 20.0;
/// The font family of the Lucide icons.
const ICON_FAMILY: &str = "lucide-icons";

/// Adds the Lucide icon font that the sidebar draws its icons with.
pub(super) fn install_icon_font(ctx: &egui::Context) {
    ctx.add_font(egui::epaint::text::FontInsert::new(
        ICON_FAMILY,
        egui::FontData::from_static(include_bytes!("../assets/lucide-icons.ttf")),
        vec![egui::epaint::text::InsertFontFamily {
            family: egui::FontFamily::Name(ICON_FAMILY.into()),
            priority: egui::epaint::text::FontPriority::Highest,
        }],
    ));
}

/// Paints a Lucide icon with its drawn lines centered on `center`. The
/// glyphs sit at the left of their box and below its middle, so centering
/// the box would leave the lines off center in a highlight.
fn paint_nav_icon(painter: &egui::Painter, center: Pos2, glyph: &str, color: Color32) {
    let galley = painter.layout_no_wrap(
        glyph.to_owned(),
        FontId::new(NAV_ICON_SIZE, egui::FontFamily::Name(ICON_FAMILY.into())),
        color,
    );
    let ink = galley.mesh_bounds;
    let pos = if ink.is_positive() {
        center - ink.center().to_vec2()
    } else {
        center - galley.size() * 0.5
    };
    painter.galley(pos, galley, color);
}

fn with_alpha(color: Color32, alpha: f32) -> Color32 {
    let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
    Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), a)
}

fn color(rgb: Rgb) -> Color32 {
    Color32::from_rgb(rgb.0, rgb.1, rgb.2)
}

/// Points scrolled per mouse wheel notch. egui scrolls 40 points per notch
/// whatever the system says, which feels slow next to other apps. Scroll the
/// system's lines per notch (3 by default) at 100/3 points each, the 100
/// points per notch that browsers use.
pub(super) fn wheel_scroll_points() -> f32 {
    const POINTS_PER_LINE: f32 = 100.0 / 3.0;
    wheel_scroll_lines() as f32 * POINTS_PER_LINE
}

fn wheel_scroll_lines() -> u32 {
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::{
            SPI_GETWHEELSCROLLLINES, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
        };
        let mut lines = 0u32;
        let read = unsafe {
            SystemParametersInfoW(
                SPI_GETWHEELSCROLLLINES,
                0,
                Some((&raw mut lines).cast()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
        };
        // WHEEL_PAGESCROLL (u32::MAX) asks for a screen per notch; a
        // generous line count is close enough for these short pages.
        if read.is_ok() && lines > 0 {
            return lines.min(12);
        }
    }
    3
}

/// System accent color, using the Windows accent palette when available.
pub(crate) fn system_accent(dark: bool) -> Color32 {
    #[cfg(windows)]
    if let Some(accent) = cached_windows_accent(dark) {
        return accent;
    }
    if dark {
        Color32::from_rgb(96, 205, 255)
    } else {
        Color32::from_rgb(0, 95, 184)
    }
}

#[cfg(windows)]
fn cached_windows_accent(dark: bool) -> Option<Color32> {
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    type AccentSlot = Option<(Instant, Option<Color32>)>;
    static CACHE: OnceLock<Mutex<[AccentSlot; 2]>> = OnceLock::new();
    let idx = usize::from(dark);
    let cache = CACHE.get_or_init(|| Mutex::new([None, None]));
    {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, color)) = guard[idx]
            && at.elapsed() < Duration::from_secs(2)
        {
            return color;
        }
    }
    let color = windows_accent(dark);
    cache.lock().unwrap_or_else(|e| e.into_inner())[idx] = Some((Instant::now(), color));
    color
}

#[cfg(windows)]
fn windows_accent(dark: bool) -> Option<Color32> {
    use windows::Win32::System::Registry::{
        HKEY_CURRENT_USER, RRF_RT_REG_BINARY, RRF_RT_REG_DWORD, RegGetValueW,
    };
    use windows::core::w;

    // AccentPalette stores 8 RGBA entries (Light3, Light2, Light1, Base, Dark1, Dark2, Dark3, ...).
    // Windows 11 uses Light2 (index 1) on dark surfaces and Dark1 (index 4) on light surfaces.
    let mut palette = [0u8; 32];
    let mut size = palette.len() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Accent"),
            w!("AccentPalette"),
            RRF_RT_REG_BINARY,
            None,
            Some(palette.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if status.is_ok() && size >= 20 {
        let offset = if dark { 4 } else { 16 };
        return Some(Color32::from_rgb(
            palette[offset],
            palette[offset + 1],
            palette[offset + 2],
        ));
    }

    // Fallback to DWM AccentColor (stored as 0xAABBGGRR).
    let mut value = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\DWM"),
            w!("AccentColor"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut size),
        )
    };
    if status.is_ok() {
        let (r, g, b) = (
            (value & 0xff) as u8,
            ((value >> 8) & 0xff) as u8,
            ((value >> 16) & 0xff) as u8,
        );
        return Some(if dark {
            let lighten = |c: u8| c + ((255 - c) as f32 * 0.45) as u8;
            Color32::from_rgb(lighten(r), lighten(g), lighten(b))
        } else {
            Color32::from_rgb(r, g, b)
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_text_uses_readable_sizes() {
        let ctx = egui::Context::default();
        let ut = UserTheme::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            apply(ui, Theme::Default, &ut);
            for (role, minimum) in [
                (egui::TextStyle::Body, 16.0),
                (egui::TextStyle::Button, 16.0),
                (egui::TextStyle::Small, 14.0),
            ] {
                assert!(role.resolve(ui.style()).size >= minimum, "{role:?}");
            }
        });
        output.textures_delta.clear();
    }

    #[test]
    fn settings_use_the_candidate_palette_in_light_and_dark_modes() {
        let ut = UserTheme::default();
        for system_theme in [egui::Theme::Light, egui::Theme::Dark] {
            let ctx = egui::Context::default();
            let input = egui::RawInput {
                system_theme: Some(system_theme),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                assert_eq!(system_light(ui), system_theme == egui::Theme::Light);
                for theme in Theme::ALL {
                    let expected = if theme == Theme::Custom {
                        ut.colors()
                    } else {
                        theme.colors(system_theme == egui::Theme::Light)
                    };
                    let appearance = apply(ui, theme, &ut);
                    assert_eq!(appearance.background, color(expected.bg), "{theme:?}");
                    assert_eq!(appearance.border, color(expected.border), "{theme:?}");
                    assert_eq!(ui.visuals().text_color(), color(expected.text), "{theme:?}");
                    assert_eq!(ui.visuals().dark_mode, expected.dark, "{theme:?}");
                }
            });
            output.textures_delta.clear();
        }
    }

    #[test]
    fn description_text_has_sufficient_contrast_on_every_theme() {
        let ut = UserTheme::default();
        for system_theme in [egui::Theme::Light, egui::Theme::Dark] {
            let ctx = egui::Context::default();
            let input = egui::RawInput {
                system_theme: Some(system_theme),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                for theme in Theme::ALL {
                    apply(ui, theme, &ut);
                    let visuals = ui.visuals();
                    let text = luminance(visuals.weak_text_color());
                    let card = luminance(visuals.faint_bg_color);
                    let contrast = (text.max(card) + 0.05) / (text.min(card) + 0.05);
                    assert!(
                        contrast >= 4.5,
                        "{theme:?} on {system_theme:?}: {contrast:.2}"
                    );
                }
            });
            output.textures_delta.clear();
        }
    }

    #[test]
    fn selected_text_and_switch_thumbs_contrast_with_the_accent() {
        let ut = UserTheme::default();
        for system_theme in [egui::Theme::Light, egui::Theme::Dark] {
            let ctx = egui::Context::default();
            let input = egui::RawInput {
                system_theme: Some(system_theme),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                for theme in Theme::ALL {
                    apply(ui, theme, &ut);
                    let selection = ui.visuals().selection;
                    let accent = selection.bg_fill;
                    for ink in [selection.stroke.color, sweet_ui::contrasting_ink(accent)] {
                        let contrast = contrast(luminance(ink), luminance(accent));
                        assert!(
                            contrast >= 4.5,
                            "{theme:?} on {system_theme:?}: {contrast:.2}"
                        );
                    }
                }
            });
            output.textures_delta.clear();
        }
    }

    #[test]
    fn nav_rows_keep_the_sidebar_margins_in_both_widths() {
        for (width, compact) in [(crate::NAV_WIDTH, 0.0), (crate::NAV_COMPACT_WIDTH, 1.0)] {
            let ctx = egui::Context::default();
            install_icon_font(&ctx);
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                ..Default::default()
            };
            let mut rows = Vec::new();
            let mut panel_rect = egui::Rect::NOTHING;
            let mut output = ctx.run_ui(input, |ui| {
                let app = apply_with_backdrop(
                    ui,
                    Theme::Dark,
                    &UserTheme::default(),
                    BackdropMode::Opaque,
                );
                // The same frame, header and rows as the app's sidebar.
                let frame = egui::Frame::new()
                    .fill(app.sidebar_fill)
                    .inner_margin(sweet_ui::margin(sweet_ui::metrics::M, sweet_ui::metrics::L));
                let panel = egui::Panel::left("nav_test")
                    .resizable(false)
                    .exact_size(width)
                    .frame(frame)
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("nav_test_scroll")
                            .auto_shrink(false)
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    rows.push(app.navigation_toggle(ui, compact).rect);
                                });
                                let item =
                                    app.navigation_item(ui, NavIcon::Input, "入力", false, compact);
                                rows.push(item.rect);
                            });
                    });
                panel_rect = panel.response.rect;
            });
            output.textures_delta.clear();
            let margin = sweet_ui::metrics::M;
            for row in &rows {
                assert!(
                    row.left() >= panel_rect.left() + margin - 0.5
                        && row.right() <= panel_rect.right() - margin + 0.5,
                    "a sidebar {width} wide must keep its margins: row {row:?}, panel {panel_rect:?}"
                );
            }
            if compact == 1.0 {
                // Icons only: each row is the icon column.
                let item = rows[1];
                assert!((item.width() - NAV_ICON_COLUMN).abs() < 0.5, "{item:?}");
            }
        }
    }

    #[test]
    fn window_translucent_follows_custom_opacity() {
        let translucent = UserTheme {
            acrylic: false,
            bg_alpha: 0.35,
            ..UserTheme::default()
        };
        assert!(window_translucent(Theme::Custom, &translucent));

        let opaque = UserTheme {
            acrylic: true,
            bg_alpha: 1.0,
            ..UserTheme::default()
        };
        assert!(!window_translucent(Theme::Custom, &opaque));
        assert!(!window_translucent(Theme::Dark, &translucent));
    }

    #[test]
    fn desired_backdrop_follows_theme_and_acrylic_settings() {
        let translucent = UserTheme {
            acrylic: true,
            acrylic_blur: AcrylicBlur::Fine,
            bg_alpha: 0.35,
            ..UserTheme::default()
        };
        assert_eq!(
            desired_backdrop(Theme::Custom, &translucent),
            BackdropMode::CustomBlur(AcrylicBlur::Fine)
        );

        let opaque_custom = UserTheme {
            acrylic: true,
            bg_alpha: 1.0,
            ..UserTheme::default()
        };
        assert_eq!(
            desired_backdrop(Theme::Custom, &opaque_custom),
            BackdropMode::Opaque
        );

        let no_acrylic_custom = UserTheme {
            acrylic: false,
            bg_alpha: 0.5,
            ..UserTheme::default()
        };
        assert_eq!(
            desired_backdrop(Theme::Custom, &no_acrylic_custom),
            BackdropMode::PlainTransparent
        );

        assert_eq!(
            desired_backdrop(Theme::Default, &translucent),
            BackdropMode::Opaque
        );
        assert_eq!(
            desired_backdrop(Theme::Dark, &translucent),
            BackdropMode::Opaque
        );
        assert_eq!(
            desired_backdrop(Theme::Light, &translucent),
            BackdropMode::Opaque
        );
    }

    #[test]
    fn translucent_backdrop_uses_transparent_clear_and_keeps_popups_opaque() {
        let ut = UserTheme {
            acrylic: true,
            acrylic_blur: AcrylicBlur::Fine,
            bg_alpha: 0.45,
            ..UserTheme::default()
        };
        for mode in [
            BackdropMode::CustomBlur(AcrylicBlur::Fine),
            BackdropMode::PlainTransparent,
        ] {
            let ctx = egui::Context::default();
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                let app = apply_with_backdrop(ui, Theme::Custom, &ut, mode);
                assert_eq!(app.clear_color, [0.0, 0.0, 0.0, 0.0], "{mode:?}");
                assert!(app.panel_fill.a() < 255, "{mode:?}");
                assert!(app.sidebar_fill.a() < 255, "{mode:?}");
                assert_eq!(
                    ui.visuals().window_fill.a(),
                    255,
                    "popups must remain opaque on {mode:?}"
                );
                assert_ne!(
                    ui.visuals().widgets.open.weak_bg_fill,
                    Color32::from_gray(27),
                    "open ComboBox button must use theme styling on {mode:?}"
                );
            });
            output.textures_delta.clear();
        }
    }

    fn contrast(a: f32, b: f32) -> f32 {
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    fn luminance(color: Color32) -> f32 {
        sweet_ui::relative_luminance(color)
    }
}
