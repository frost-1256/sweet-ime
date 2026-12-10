//! Shared look for Sweet IME's settings app and installer: Japanese system
//! font, spacing, and Windows 11 style cards and switches.

pub use eframe;
use eframe::egui::{self, Color32, CornerRadius, Frame, Margin, RichText, Stroke, Vec2};

/// The app icon for window title bars and taskbars.
pub fn app_icon() -> egui::IconData {
    eframe::icon_data::from_png_bytes(include_bytes!("../../../assets/icon/sweet-ime-64.png"))
        .expect("bundled icon")
}

/// Shared sizes. Every gap and padding is one of the spacing steps and every
/// corner one of the radii, so all pages share one rhythm.
pub mod metrics {
    /// Spacing steps.
    pub const XS: f32 = 4.0;
    pub const S: f32 = 8.0;
    pub const M: f32 = 12.0;
    pub const L: f32 = 16.0;
    pub const XL: f32 = 24.0;
    /// Items inside a control or a list, such as a chosen segment or row.
    pub const RADIUS_SMALL: u8 = 4;
    /// Buttons, text fields, drop-downs and navigation items.
    pub const RADIUS_CONTROL: u8 = 6;
    /// Cards, popups and theme tiles.
    pub const RADIUS_CARD: u8 = 8;
    /// Badges, fully rounded at their height.
    pub const RADIUS_PILL: u8 = 10;
}
use metrics::{L, M, RADIUS_CARD, RADIUS_CONTROL, RADIUS_PILL, RADIUS_SMALL, S, XS};

/// Margin of `x` on the left and right and `y` on the top and bottom.
pub fn margin(x: f32, y: f32) -> Margin {
    let clamp = |v: f32| {
        if v.is_finite() {
            v.round().clamp(i8::MIN as f32, i8::MAX as f32) as i8
        } else {
            0
        }
    };
    Margin::symmetric(clamp(x), clamp(y))
}

/// Applies the shared corner radii to `visuals`.
pub fn apply_shapes(visuals: &mut egui::Visuals) {
    for w in [
        &mut visuals.widgets.noninteractive,
        &mut visuals.widgets.inactive,
        &mut visuals.widgets.hovered,
        &mut visuals.widgets.active,
        &mut visuals.widgets.open,
    ] {
        w.corner_radius = CornerRadius::same(RADIUS_CONTROL);
    }
    visuals.window_corner_radius = CornerRadius::same(RADIUS_CARD);
    visuals.menu_corner_radius = CornerRadius::same(RADIUS_CARD);
    // Round slider knobs, like the switch knobs.
    visuals.handle_shape = egui::style::HandleShape::Circle;
}

/// Applies fonts and spacing. Call once from the app constructor.
pub fn setup(ctx: &egui::Context) {
    install_fonts(ctx);
    // Room for the extra pass that setting rows request when they first
    // measure their height, also on the first frame.
    ctx.options_mut(|o| o.max_passes = std::num::NonZeroUsize::new(3).unwrap());
    ctx.all_styles_mut(|s| {
        apply_shapes(&mut s.visuals);
        s.spacing.item_spacing = Vec2::splat(S);
        s.spacing.button_padding = Vec2::new(L, 6.0);
        // Rows start as tall as a button, so labels center beside buttons
        // added after them.
        s.spacing.interact_size.y = 32.0;
        s.text_styles
            .insert(egui::TextStyle::Body, egui::FontId::proportional(15.0));
        s.text_styles
            .insert(egui::TextStyle::Button, egui::FontId::proportional(15.0));
        s.text_styles
            .insert(egui::TextStyle::Heading, egui::FontId::proportional(26.0));
        s.text_styles
            .insert(egui::TextStyle::Small, egui::FontId::proportional(12.5));
    });
}

fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    // Keep the Japanese UI fonts first for consistent text metrics.
    let mut loaded = Vec::new();
    let mut font_files: std::collections::HashMap<String, Option<egui::FontData>> =
        std::collections::HashMap::new();
    let mut load_font = |path: &str| {
        font_files
            .entry(path.to_owned())
            .or_insert_with_key(|path| std::fs::read(path).ok().map(egui::FontData::from_owned))
            .clone()
    };
    for (name, path, index, weight) in system_fonts() {
        if let Some(data) = load_font(&path) {
            let data = prepare_face(data, &name, index, weight);
            fonts
                .font_data
                .insert(name.clone(), std::sync::Arc::new(data));
            loaded.push(name);
        }
    }
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        let list = fonts.families.entry(family).or_default();
        for (i, name) in loaded.iter().enumerate() {
            list.insert(i, name.clone());
        }
    }
    // Bold faces first, then the regular chain for the characters they lack.
    // Without a bold face the family falls back to regular text.
    let mut bold = Vec::new();
    for (name, path, index, weight) in bold_fonts() {
        if let Some(data) = load_font(&path) {
            let data = prepare_face(data, &name, index, weight);
            fonts
                .font_data
                .insert(name.clone(), std::sync::Arc::new(data));
            bold.push(name);
        }
    }
    let regular = fonts.families[&egui::FontFamily::Proportional].clone();
    bold.extend(regular);
    fonts.families.insert(bold_family(), bold);
    ctx.set_fonts(fonts);
}

/// Selects face `index` of a font file, nudges it vertically, and sets the
/// weight of a variable font.
///
/// egui draws a variable font at its default location unless told
/// otherwise, and some defaults are the lightest weight: Noto Sans CJK's
/// variable font, Fedora's Japanese default, defaults to Thin (100), which
/// draws thin, ragged text. Use `weight` (an OpenType `wght` value), or
/// Regular (400) when none is given.
fn prepare_face(
    mut data: egui::FontData,
    name: &str,
    index: u32,
    weight: Option<f32>,
) -> egui::FontData {
    data.index = index;
    data.tweak.y_offset_factor = y_offset_factor_for(name);
    if let Some(axis) = data
        .variation_axes()
        .into_iter()
        .find(|axis| axis.tag.to_be_bytes() == *b"wght")
    {
        let wght = weight
            .unwrap_or(400.0)
            .clamp(axis.range.min, axis.range.max);
        if (wght - axis.default).abs() > 0.5 {
            data.tweak.coords = egui::epaint::text::VariationCoords::new([(b"wght", wght)]);
        }
    }
    data
}

/// The font family for bold text, such as **bold** in release notes.
pub fn bold_family() -> egui::FontFamily {
    egui::FontFamily::Name("bold".into())
}

/// A font to load: registered name, file, face index, and the OpenType
/// weight to use when the face is a variable font.
type FontSpec = (String, String, u32, Option<f32>);

/// OpenType weight of bold text.
const BOLD_WEIGHT: f32 = 700.0;

/// Bold UI fonts.
#[cfg(windows)]
fn bold_fonts() -> Vec<FontSpec> {
    let directory = std::env::var_os("WINDIR")
        .map_or_else(
            || std::path::PathBuf::from(r"C:\Windows"),
            std::path::PathBuf::from,
        )
        .join("Fonts");
    [
        ("yugothic_bold", "YuGothB.ttc", 1),
        ("segoe_bold", "segoeuib.ttf", 0),
    ]
    .into_iter()
    .map(|(name, file, index)| {
        (
            name.into(),
            directory.join(file).to_string_lossy().into_owned(),
            index,
            Some(BOLD_WEIGHT),
        )
    })
    .collect()
}

#[cfg(target_os = "macos")]
fn bold_fonts() -> Vec<FontSpec> {
    vec![(
        "hiragino_bold".into(),
        "/System/Library/Fonts/ヒラギノ角ゴシック W6.ttc".into(),
        0,
        Some(BOLD_WEIGHT),
    )]
}

#[cfg(not(any(windows, target_os = "macos")))]
fn trusted_font_tool(path: &std::path::Path) -> bool {
    use std::os::unix::fs::MetadataExt;

    let Some(parent) = path.parent() else {
        return false;
    };
    let root_file = |m: &std::fs::Metadata| m.uid() == 0 && m.mode() & 0o022 == 0;
    let root_dir = |m: &std::fs::Metadata| {
        m.is_dir() && m.uid() == 0 && (m.mode() & 0o022 == 0 || m.mode() & 0o1002 == 0o1000)
    };
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_file() || !root_file(&meta) {
        return false;
    }
    parent
        .ancestors()
        .all(|ancestor| std::fs::symlink_metadata(ancestor).is_ok_and(|m| root_dir(&m)))
}

#[cfg(not(any(windows, target_os = "macos")))]
fn trusted_fc_match() -> std::process::Command {
    let blocked = || std::process::Command::new("/nonexistent/sweet-ime-fc-match");
    for dir in ["/usr/bin", "/bin"] {
        let candidate = std::path::Path::new(dir).join("fc-match");
        match std::fs::canonicalize(&candidate) {
            Ok(real) if trusted_font_tool(&real) => return std::process::Command::new(real),
            Ok(_) => return blocked(),
            Err(_) => {}
        }
    }
    if let Some(real) = std::env::var_os("PATH").and_then(|dirs| {
        std::env::split_paths(&dirs).find_map(|dir| {
            std::fs::canonicalize(dir.join("fc-match"))
                .ok()
                .filter(|path| trusted_font_tool(path))
        })
    }) {
        return std::process::Command::new(real);
    }
    blocked()
}

/// fontconfig's bold Japanese match.
#[cfg(not(any(windows, target_os = "macos")))]
fn bold_fonts() -> Vec<FontSpec> {
    let out = trusted_fc_match()
        .args([
            "-f",
            "%{file}\t%{index}\t%{weight}",
            "sans-serif:lang=ja:weight=bold",
        ])
        .output();
    let Some(out) = out.ok().filter(|out| out.status.success()) else {
        return Vec::new();
    };
    fontconfig_bold(&String::from_utf8_lossy(&out.stdout))
        .into_iter()
        .collect()
}

#[cfg(any(test, not(any(windows, target_os = "macos"))))]
fn fontconfig_bold(output: &str) -> Option<FontSpec> {
    let mut f = output.trim_end().split('\t');
    let (file, index) = (f.next()?, f.next()?.trim().parse::<u32>().ok()?);
    if file.is_empty() {
        return None;
    }
    // A variable font without a named bold instance still has the axis.
    let weight = f.next().and_then(fontconfig_weight).unwrap_or(BOLD_WEIGHT);
    Some((
        "ja_bold".into(),
        file.to_owned(),
        index & 0xffff,
        Some(weight),
    ))
}

/// OpenType `wght` for a fontconfig weight such as `80` (regular) or `200`
/// (bold), as fontconfig's `FcWeightToOpenType` maps it. A range such as
/// `[0 210]`, which fontconfig reports for a whole variable font, is `None`.
#[cfg(any(test, not(any(windows, target_os = "macos"))))]
fn fontconfig_weight(text: &str) -> Option<f32> {
    const MAP: [(f32, f32); 12] = [
        (0.0, 100.0),
        (40.0, 200.0),
        (50.0, 300.0),
        (55.0, 350.0),
        (75.0, 380.0),
        (80.0, 400.0),
        (100.0, 500.0),
        (180.0, 600.0),
        (200.0, 700.0),
        (205.0, 800.0),
        (210.0, 900.0),
        (215.0, 1000.0),
    ];
    let fc: f32 = text.trim().parse().ok()?;
    if !fc.is_finite() {
        return None;
    }
    let fc = fc.clamp(0.0, 215.0);
    MAP.windows(2).find_map(|pair| {
        let ((a, oa), (b, ob)) = (pair[0], pair[1]);
        (fc <= b).then(|| oa + (ob - oa) * (fc - a) / (b - a))
    })
}

/// Vertical glyph nudge for a primary font, as a fraction of the font size.
///
/// egui centers the line box, but each font puts its ink at a different
/// height inside it. Measured against the ink bounds: Yu Gothic UI needs
/// -0.05, Noto Sans CJK (fontconfig's Linux Japanese match) needs -0.15,
/// and Meiryo / Hiragino need +0.25.
fn y_offset_factor_for(name: &str) -> f32 {
    match name {
        "yugothic" | "yugothic_bold" => -0.05,
        "meiryo" | "hiragino" | "hiragino_bold" => 0.25,
        "ja" | "ja_bold" => -0.15,
        _ => 0.0,
    }
}

/// UI fonts in fallback order.
#[cfg(windows)]
fn system_fonts() -> Vec<FontSpec> {
    let directory = std::env::var_os("WINDIR")
        .map_or_else(
            || std::path::PathBuf::from(r"C:\Windows"),
            std::path::PathBuf::from,
        )
        .join("Fonts");
    [
        ("yugothic", "YuGothM.ttc", 1),
        ("meiryo", "meiryo.ttc", 0),
        ("yahei", "msyh.ttc", 0),
        ("jhenghei", "msjh.ttc", 0),
        ("malgun", "malgun.ttf", 0),
        ("emoji", "seguiemj.ttf", 0),
        ("segoe", "segoeui.ttf", 0),
        ("nirmala", "Nirmala.ttc", 0),
        ("leelawadee", "LeelawUI.ttf", 0),
        ("ebrima", "ebrima.ttf", 0),
        ("segoe_symbol", "seguisym.ttf", 0),
    ]
    .into_iter()
    .map(|(name, file, index)| {
        (
            name.into(),
            directory.join(file).to_string_lossy().into_owned(),
            index,
            None,
        )
    })
    .collect()
}

#[cfg(target_os = "macos")]
fn system_fonts() -> Vec<FontSpec> {
    [
        ("hiragino", "ヒラギノ角ゴシック W3.ttc"),
        ("pingfang", "PingFang.ttc"),
        ("songti", "Supplemental/Songti.ttc"),
        ("korean", "AppleSDGothicNeo.ttc"),
        ("emoji", "Apple Color Emoji.ttc"),
        ("arial", "Supplemental/Arial.ttf"),
        ("arabic", "GeezaPro.ttc"),
        ("hebrew", "Supplemental/ArialHB.ttc"),
        ("devanagari", "Supplemental/Devanagari Sangam MN.ttc"),
        ("bangla", "Supplemental/Bangla Sangam MN.ttc"),
        ("thai", "Thonburi.ttc"),
        ("khmer", "Supplemental/Khmer Sangam MN.ttf"),
        ("ethiopic", "Supplemental/Kefa.ttc"),
    ]
    .into_iter()
    .map(|(name, file)| {
        (
            name.into(),
            format!("/System/Library/Fonts/{file}"),
            0,
            None,
        )
    })
    .collect()
}

/// Use fontconfig's ordered fallback chain, prioritizing its Japanese match.
#[cfg(not(any(windows, target_os = "macos")))]
fn system_fonts() -> Vec<FontSpec> {
    let out = trusted_fc_match()
        .args([
            "-s",
            "-f",
            "%{file}\t%{index}\t%{lang}\t%{weight}\n",
            "sans-serif:lang=ja",
        ])
        .output();
    match out {
        Ok(out) if out.status.success() => fontconfig_fonts(&String::from_utf8_lossy(&out.stdout)),
        _ => Vec::new(),
    }
}

#[cfg(any(test, not(any(windows, target_os = "macos"))))]
fn fontconfig_fonts(output: &str) -> Vec<FontSpec> {
    let mut seen = std::collections::HashSet::new();
    let mut has_japanese_match = false;
    let mut fonts: Vec<_> = output
        .lines()
        .enumerate()
        .filter_map(|(i, line)| {
            let mut f = line.split('\t');
            let (file, index, langs) = (f.next()?, f.next()?, f.next()?);
            // A named instance's weight; a whole variable font gets Regular.
            let weight = f.next().and_then(fontconfig_weight);
            let supported = [".ttf", ".otf", ".ttc", ".otc"]
                .iter()
                .any(|ext| file.to_ascii_lowercase().ends_with(ext));
            // The upper bits select a named instance of a variable font.
            let index = index.trim().parse::<u32>().ok()? & 0xffff;
            if !supported || !seen.insert((file, index)) {
                return None;
            }
            let name = if !has_japanese_match && langs.split('|').any(|lang| lang == "ja") {
                has_japanese_match = true;
                "ja".into()
            } else {
                format!("fontconfig-{i}")
            };
            Some((name, file.to_owned(), index, weight))
        })
        .collect();
    if let Some(index) = fonts.iter().position(|(name, _, _, _)| name == "ja") {
        let primary = fonts.remove(index);
        fonts.insert(0, primary);
    }
    fonts
}

/// The style's animation time for the widget `id`, or zero when the widget
/// was not drawn in the previous frame. Automatic ids repeat across pages,
/// so without this a widget on a newly opened page would animate from the
/// state of another page's widget.
fn animation_time(ui: &egui::Ui, id: egui::Id) -> f32 {
    let frame = ui.ctx().cumulative_frame_nr();
    let key = id.with("sweet_ui_drawn");
    let last: Option<u64> = ui.ctx().data_mut(|d| {
        let last = d.get_temp(key);
        d.insert_temp(key, frame);
        last
    });
    if last.is_some_and(|last| last + 1 >= frame) {
        ui.style().animation_time
    } else {
        0.0
    }
}

/// A Windows 11 style on/off switch.
pub fn toggle(ui: &mut egui::Ui, on: &mut bool) -> egui::Response {
    let size = Vec2::new(40.0, 20.0);
    let (rect, mut response) = ui.allocate_exact_size(size, egui::Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    let time = animation_time(ui, response.id);
    let t = ui.ctx().animate_bool_with_time(response.id, *on, time);
    let accent = ui.visuals().selection.bg_fill;
    let off_stroke = ui.visuals().widgets.inactive.fg_stroke.color;
    let radius = rect.height() / 2.0;
    let painter = ui.painter();
    if *on {
        painter.rect_filled(rect, radius, accent);
    } else {
        painter.rect_stroke(
            rect,
            radius,
            Stroke::new(1.0, off_stroke),
            egui::StrokeKind::Inside,
        );
    }
    let knob_r = if *on { 6.0 } else { 5.0 } + if response.hovered() { 1.0 } else { 0.0 };
    let x = egui::lerp((rect.left() + radius)..=(rect.right() - radius), t);
    let knob = if *on {
        contrasting_ink(accent)
    } else {
        off_stroke
    };
    painter.circle_filled(egui::pos2(x, rect.center().y), knob_r, knob);
    response
        .widget_info(|| egui::WidgetInfo::selected(egui::Role::Switch, ui.is_enabled(), *on, ""));
    response
}

/// Height of a slider row. egui sizes a slider's knob from the slider's
/// height, so this keeps the knob about as large as a switch knob.
const SLIDER_HEIGHT: f32 = 20.0;

/// Adds `slider` with a knob sized to match [`toggle`].
pub fn slider(ui: &mut egui::Ui, slider: egui::Slider<'_>) -> egui::Response {
    ui.scope(|ui| {
        ui.spacing_mut().interact_size.y = SLIDER_HEIGHT;
        ui.add(slider)
    })
    .inner
}

/// A check box drawn like [`toggle`]: an outlined box when off, and a box in
/// the accent color with a check mark when on. Clicking the label toggles it.
pub fn checkbox(ui: &mut egui::Ui, on: &mut bool, label: &str) -> egui::Response {
    const BOX: f32 = 18.0;
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        egui::TextStyle::Body.resolve(ui.style()),
        ui.visuals().text_color(),
    );
    let gap = S;
    let height = BOX.max(galley.size().y);
    let size = Vec2::new(BOX + gap + galley.size().x, height);
    let (rect, mut response) = ui.allocate_exact_size(size, egui::Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    let time = animation_time(ui, response.id);
    let t = ui.ctx().animate_bool_with_time(response.id, *on, time);
    let accent = ui.visuals().selection.bg_fill;
    let mut off_stroke = ui.visuals().widgets.inactive.fg_stroke.color;
    if response.hovered() {
        off_stroke = ui.visuals().text_color();
    }
    let box_rect = egui::Rect::from_min_size(
        egui::pos2(rect.left(), rect.center().y - BOX / 2.0),
        Vec2::splat(BOX),
    );
    let painter = ui.painter();
    let radius = CornerRadius::same(RADIUS_SMALL);
    if t > 0.0 {
        painter.rect_filled(box_rect, radius, accent.gamma_multiply(t));
    }
    if t < 1.0 {
        painter.rect_stroke(
            box_rect,
            radius,
            Stroke::new(1.0, off_stroke.gamma_multiply(1.0 - t)),
            egui::StrokeKind::Inside,
        );
    }
    if t > 0.0 {
        let ink = contrasting_ink(accent).gamma_multiply(t);
        let c = box_rect.center();
        let points = vec![
            egui::pos2(c.x - 4.5, c.y + 0.5),
            egui::pos2(c.x - 1.5, c.y + 3.5),
            egui::pos2(c.x + 4.5, c.y - 3.5),
        ];
        painter.add(egui::Shape::line(points, Stroke::new(1.8, ink)));
    }
    let text_pos = egui::pos2(
        box_rect.right() + gap,
        rect.center().y - galley.size().y / 2.0,
    );
    painter.galley(text_pos, galley, ui.visuals().text_color());
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::CheckBox, ui.is_enabled(), *on, label)
    });
    response
}

/// The fill of a chosen item on `surface`: a tint of the accent color that
/// keeps the normal text color readable.
fn chosen_fill(visuals: &egui::Visuals, surface: Color32) -> Color32 {
    let tint = if visuals.dark_mode { 0.38 } else { 0.28 };
    surface.lerp_to_gamma(visuals.selection.bg_fill, tint)
}

/// The fill of a hovered item on `surface`.
fn hover_fill(visuals: &egui::Visuals, surface: Color32) -> Color32 {
    surface.lerp_to_gamma(visuals.text_color(), 0.08)
}

/// A drop-down list in the app's style: a rounded list with roomy rows and
/// the chosen row tinted with the accent color. Configure it further like
/// any [`egui::ComboBox`] and fill it with `selectable_label` or
/// `selectable_value`.
pub fn dropdown(
    ui: &egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    selected_text: impl Into<egui::WidgetText>,
) -> egui::ComboBox<'static> {
    // The popup lives in its own layer with the context's style, so carry the
    // page's colors over to it.
    let base: egui::Style = (**ui.style()).clone();
    egui::ComboBox::from_id_salt(id_salt)
        .selected_text(selected_text.into())
        .popup_style(egui::style::StyleModifier::from(
            move |s: &mut egui::Style| {
                *s = base.clone();
                let surface = s.visuals.window_fill;
                let chosen = chosen_fill(&s.visuals, surface);
                let hover = hover_fill(&s.visuals, surface);
                let text = s.visuals.text_color();
                s.visuals.selection.bg_fill = chosen;
                s.visuals.selection.stroke = Stroke::new(1.0, text);
                s.visuals.popup_shadow = egui::Shadow {
                    offset: [0, 4],
                    blur: 16,
                    spread: 0,
                    color: Color32::from_black_alpha(60),
                };
                s.spacing.menu_margin = Margin::same(XS as i8);
                s.spacing.item_spacing.y = XS;
                s.spacing.interact_size.y = 28.0;
                s.spacing.button_padding = Vec2::new(M, 5.0);
                for w in [
                    &mut s.visuals.widgets.inactive,
                    &mut s.visuals.widgets.hovered,
                    &mut s.visuals.widgets.active,
                    &mut s.visuals.widgets.open,
                ] {
                    w.corner_radius = CornerRadius::same(RADIUS_SMALL);
                    w.expansion = 0.0;
                    w.bg_stroke = Stroke::NONE;
                }
                s.visuals.widgets.hovered.weak_bg_fill = hover;
                s.visuals.widgets.hovered.bg_fill = hover;
            },
        ))
}

/// A Windows 11 style segmented control for one of a few `options`. The
/// chosen segment is tinted with the accent color and marked with a short
/// accent bar; it slides to a newly chosen segment over the style's
/// animation time. The response is marked changed when the user picks
/// another option.
pub fn segmented<T: PartialEq + Copy>(
    ui: &mut egui::Ui,
    value: &mut T,
    options: &[(T, &str)],
) -> egui::Response {
    const PAD_X: f32 = L;
    const HEIGHT: f32 = 34.0;
    // The inset makes the chosen segment's corners RADIUS_SMALL.
    const INSET: f32 = (RADIUS_CONTROL - RADIUS_SMALL) as f32;
    const GAP: f32 = 2.0;
    let font = egui::TextStyle::Button.resolve(ui.style());
    let galleys: Vec<_> = options
        .iter()
        .map(|(_, label)| {
            ui.painter()
                .layout_no_wrap((*label).to_owned(), font.clone(), Color32::PLACEHOLDER)
        })
        .collect();
    let widths: Vec<f32> = galleys.iter().map(|g| g.size().x + 2.0 * PAD_X).collect();
    let gaps = GAP * options.len().saturating_sub(1) as f32;
    let total = Vec2::new(widths.iter().sum::<f32>() + gaps + 2.0 * INSET, HEIGHT);
    let (rect, mut response) = ui.allocate_exact_size(total, egui::Sense::hover());
    let visuals = ui.visuals().clone();
    let track = visuals.widgets.inactive.weak_bg_fill;
    let radius = RADIUS_CONTROL as f32;
    let inner_radius = RADIUS_SMALL as f32;
    let painter = ui.painter().clone();
    painter.rect(
        rect,
        radius,
        track,
        visuals.widgets.inactive.bg_stroke,
        egui::StrokeKind::Inside,
    );

    let mut segments = Vec::with_capacity(options.len());
    let mut x = rect.left() + INSET;
    for width in &widths {
        segments.push(egui::Rect::from_min_size(
            egui::pos2(x, rect.top() + INSET),
            Vec2::new(*width, HEIGHT - 2.0 * INSET),
        ));
        x += width + GAP;
    }
    let mut hovered = None;
    let enabled = ui.is_enabled();
    for (i, ((option, label), segment)) in options.iter().zip(&segments).enumerate() {
        let r = ui.interact(*segment, response.id.with(i), egui::Sense::click());
        if r.clicked() && *value != *option {
            *value = *option;
            response.mark_changed();
        }
        let selected = *value == *option;
        r.widget_info(|| {
            egui::WidgetInfo::selected(egui::Role::RadioButton, enabled, selected, *label)
        });
        if r.hovered() {
            hovered = Some(i);
        }
    }
    let chosen = options.iter().position(|(option, _)| *option == *value);

    if let Some(i) = hovered.filter(|i| Some(*i) != chosen) {
        painter.rect_filled(segments[i], inner_radius, hover_fill(&visuals, track));
    }
    if let Some(i) = chosen {
        let time = animation_time(ui, response.id);
        let ctx = ui.ctx();
        let origin_x = rect.left();
        let left = ctx.animate_value_with_time(
            response.id.with("left"),
            segments[i].left() - origin_x,
            time,
        );
        let right = ctx.animate_value_with_time(
            response.id.with("right"),
            segments[i].right() - origin_x,
            time,
        );
        let thumb = egui::Rect::from_x_y_ranges(
            (origin_x + left)..=(origin_x + right),
            segments[i].y_range(),
        );
        painter.rect_filled(thumb, inner_radius, chosen_fill(&visuals, track));
        let bar = egui::Rect::from_center_size(
            egui::pos2(thumb.center().x, thumb.bottom() - 3.0),
            Vec2::new(14.0, 3.0),
        );
        painter.rect_filled(bar, 1.5, visuals.selection.bg_fill);
    }
    for (i, (galley, segment)) in galleys.into_iter().zip(&segments).enumerate() {
        let ink = if Some(i) == chosen {
            visuals.strong_text_color()
        } else {
            visuals.text_color()
        };
        // Center the text in the space above the accent bar.
        let pos = segment.center() - galley.size() / 2.0 - Vec2::new(0.0, 1.5);
        painter.galley(pos, galley, ink);
    }
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::Role::RadioGroup,
            enabled,
            chosen.map_or("", |i| options[i].1),
        )
    });
    response
}

/// Muted rose-crimson dot color shared with the TSF private-mode indicators.
pub const PRIVATE_RED: Color32 = Color32::from_rgb(201, 93, 99);

/// A small label such as a status, in `ink` on `fill`.
pub fn badge(ui: &mut egui::Ui, text: &str, fill: Color32, ink: Color32) {
    paint_chip(ui, text, &badge_style(fill, ink), None);
}

fn badge_style(fill: Color32, ink: Color32) -> ChipStyle {
    ChipStyle {
        font: egui::FontId::proportional(11.5),
        strong: true,
        fill,
        border: Color32::TRANSPARENT,
        ink,
        pad: Vec2::new(7.0, 3.0),
        radius: Some(RADIUS_PILL),
        compact: true,
    }
}

/// Subtle private-mode dot indicator (filled with halo when `active`, hollow ring when off).
pub fn private_dot(ui: &mut egui::Ui, active: bool) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(14.0), egui::Sense::hover());
    let center = rect.center();
    let painter = ui.painter();
    if active {
        let halo =
            Color32::from_rgba_unmultiplied(PRIVATE_RED.r(), PRIVATE_RED.g(), PRIVATE_RED.b(), 52);
        painter.circle_filled(center, 6.2, halo);
        painter.circle_filled(center, 3.8, PRIVATE_RED);
    } else {
        painter.circle_stroke(
            center,
            4.2,
            Stroke::new(1.3, ui.visuals().weak_text_color()),
        );
    }
}

struct ChipStyle {
    font: egui::FontId,
    strong: bool,
    fill: Color32,
    border: Color32,
    ink: Color32,
    /// Space around the text.
    pad: Vec2,
    /// Corner radius; `None` rounds the ends fully.
    radius: Option<u8>,
    /// Size the text box by the font size instead of the line height. The
    /// Japanese fallback font's line is much taller than its letters.
    compact: bool,
}

/// The title of a [`title_with_chips`] row: chips are centered on its letters.
#[derive(Clone, Copy)]
struct ChipLine {
    height: f32,
    ink_center: f32,
}

/// Bounds of the drawn glyphs, relative to the galley.
fn ink_rect(galley: &egui::Galley) -> egui::Rect {
    galley.rows.iter().fold(egui::Rect::NOTHING, |rect, row| {
        rect.union(row.visuals.mesh_bounds.translate(row.pos.to_vec2()))
    })
}

fn paint_chip(ui: &mut egui::Ui, text: &str, style: &ChipStyle, line: Option<ChipLine>) {
    let mut rich = RichText::new(text)
        .font(style.font.clone())
        .color(style.ink);
    if style.strong {
        rich = rich.strong();
    }
    let galley = egui::WidgetText::from(rich).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Body,
    );
    let text_height = if style.compact {
        style.font.size
    } else {
        galley.size().y
    };
    let size = (Vec2::new(galley.size().x, text_height) + style.pad * 2.0).ceil();
    let allocated = Vec2::new(size.x, line.map_or(size.y, |l| l.height.max(size.y)));
    let (slot, _) = ui.allocate_exact_size(allocated, egui::Sense::hover());
    let center_y = line.map_or(slot.center().y, |l| slot.top() + l.ink_center);
    let rect = egui::Rect::from_center_size(egui::pos2(slot.center().x, center_y), size);
    let radius = style
        .radius
        .unwrap_or_else(|| (rect.height() * 0.5).round() as u8);
    let rounding = CornerRadius::same(radius);
    let painter = ui.painter();
    painter.rect(
        rect,
        rounding,
        style.fill,
        Stroke::new(1.0, style.border),
        egui::StrokeKind::Inside,
    );
    // Center the letters, not the line box, which sits higher or lower
    // depending on which font supplied the glyphs.
    let ink = ink_rect(&galley);
    let ink_center = if ink.is_positive() {
        ink.center()
    } else {
        (galley.size() * 0.5).to_pos2()
    };
    let pos = egui::emath::GuiRounding::round_to_pixels(
        rect.center() - ink_center.to_vec2(),
        painter.pixels_per_point(),
    );
    painter.galley(pos, galley, style.ink);
}

/// One wrapping row with `title` followed by chips ([`ChipRow::badge`],
/// [`ChipRow::pill`], [`ChipRow::note`]) centered on the title's letters.
/// Next to a plain label they would line up with its line box instead.
pub fn title_with_chips<R>(
    ui: &mut egui::Ui,
    title: RichText,
    chips: impl FnOnce(&mut ChipRow<'_>) -> R,
) -> R {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = S;
        // Lay the title out as a label would, wrapping within the column.
        let (pos, galley, _) = egui::Label::new(title).selectable(false).layout_in_ui(ui);
        // Chips follow the title's last row, so center them on it.
        let line = match galley.rows.last() {
            Some(row) => {
                let rect = row.rect();
                let ink = row.visuals.mesh_bounds.translate(row.pos.to_vec2());
                ChipLine {
                    height: rect.height(),
                    ink_center: if ink.is_positive() {
                        ink.center().y - rect.top()
                    } else {
                        rect.height() * 0.5
                    },
                }
            }
            None => ChipLine {
                height: galley.size().y,
                ink_center: galley.size().y * 0.5,
            },
        };
        let color = ui.visuals().text_color();
        ui.painter()
            .add(egui::epaint::TextShape::new(pos, galley, color));
        chips(&mut ChipRow { ui, line })
    })
    .inner
}

/// The chips after a [`title_with_chips`] title.
pub struct ChipRow<'a> {
    ui: &'a mut egui::Ui,
    line: ChipLine,
}

impl ChipRow<'_> {
    /// A [`badge`] centered on the title.
    pub fn badge(&mut self, text: &str, fill: Color32, ink: Color32) {
        paint_chip(self.ui, text, &badge_style(fill, ink), Some(self.line));
    }

    /// A [`pill_chip`] centered on the title.
    pub fn pill(&mut self, text: &str, accented: bool) {
        let style = pill_style(self.ui, accented);
        paint_chip(self.ui, text, &style, Some(self.line));
    }

    /// Small, weak text centered on the title.
    pub fn note(&mut self, text: &str) {
        let style = ChipStyle {
            font: egui::TextStyle::Small.resolve(self.ui.style()),
            strong: false,
            fill: Color32::TRANSPARENT,
            border: Color32::TRANSPARENT,
            ink: self.ui.visuals().weak_text_color(),
            pad: Vec2::ZERO,
            radius: Some(0),
            compact: true,
        };
        paint_chip(self.ui, text, &style, Some(self.line));
    }
}

/// Keycap-styled chip for key labels and short input shortcuts.
pub fn keycap(ui: &mut egui::Ui, text: &str) {
    let visuals = ui.visuals();
    let fill = if visuals.dark_mode {
        Color32::from_rgba_unmultiplied(255, 255, 255, 22)
    } else {
        Color32::from_rgba_unmultiplied(15, 23, 42, 16)
    };
    let style = ChipStyle {
        font: egui::FontId::proportional(12.5),
        strong: false,
        fill,
        border: visuals.widgets.inactive.bg_stroke.color,
        ink: visuals.strong_text_color(),
        pad: Vec2::new(7.0, 2.0),
        radius: Some(RADIUS_SMALL + 1),
        compact: false,
    };
    paint_chip(ui, text, &style, None);
}

/// Compact rounded metadata pill, optionally emphasized with the active theme accent.
pub fn pill_chip(ui: &mut egui::Ui, text: &str, accented: bool) {
    let style = pill_style(ui, accented);
    paint_chip(ui, text, &style, None);
}

fn pill_style(ui: &egui::Ui, accented: bool) -> ChipStyle {
    let visuals = ui.visuals();
    let accent = visuals.selection.bg_fill;
    let (fill, border, ink) = if accented {
        (
            Color32::from_rgba_unmultiplied(
                accent.r(),
                accent.g(),
                accent.b(),
                if visuals.dark_mode { 36 } else { 24 },
            ),
            Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 140),
            visuals.hyperlink_color,
        )
    } else {
        (
            if visuals.dark_mode {
                Color32::from_rgba_unmultiplied(255, 255, 255, 18)
            } else {
                Color32::from_rgba_unmultiplied(15, 23, 42, 12)
            },
            visuals.widgets.noninteractive.bg_stroke.color,
            visuals.weak_text_color(),
        )
    };
    ChipStyle {
        font: egui::FontId::proportional(11.5),
        strong: false,
        fill,
        border,
        ink,
        pad: Vec2::new(7.0, 2.0),
        radius: None,
        compact: false,
    }
}

/// Right-aligned status pill shown in page headers while private mode is enabled.
pub fn private_status_pill(ui: &mut egui::Ui) {
    let visuals = ui.visuals();
    let text_color = visuals.text_color();
    let fill = Color32::from_rgba_unmultiplied(
        PRIVATE_RED.r(),
        PRIVATE_RED.g(),
        PRIVATE_RED.b(),
        if visuals.dark_mode { 40 } else { 28 },
    );
    let border =
        Color32::from_rgba_unmultiplied(PRIVATE_RED.r(), PRIVATE_RED.g(), PRIVATE_RED.b(), 120);
    Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(RADIUS_PILL))
        .inner_margin(margin(S, 3.0))
        .show(ui, |ui| {
            ui.spacing_mut().interact_size.y = 0.0;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                private_dot(ui, true);
                ui.label(
                    RichText::new("プライベートモード中")
                        .size(12.0)
                        .strong()
                        .color(text_color),
                );
            });
        });
}

/// Black or white, whichever contrasts more with `background`.
pub fn contrasting_ink(background: Color32) -> Color32 {
    // At this relative luminance black and white have equal contrast ratios.
    if relative_luminance(background) >= 0.179 {
        Color32::BLACK
    } else {
        Color32::WHITE
    }
}

/// WCAG relative luminance of an sRGB color.
pub fn relative_luminance(color: Color32) -> f32 {
    let linear = egui::Rgba::from(color);
    0.2126 * linear.r() + 0.7152 * linear.g() + 0.0722 * linear.b()
}

/// A settings card: title and description on the left, `control` on the right.
pub fn card(ui: &mut egui::Ui, title: &str, desc: &str, control: impl FnOnce(&mut egui::Ui)) {
    card_inner(ui, title, desc, control);
}

/// A subtle section heading placed above a group of related settings.
pub fn section_header(ui: &mut egui::Ui, text: &str) {
    ui.add_space(S);
    ui.label(RichText::new(text).size(13.5).strong().weak());
}

fn row_hover_fill(visuals: &egui::Visuals) -> Color32 {
    if visuals.dark_mode {
        Color32::from_rgba_unmultiplied(255, 255, 255, 11)
    } else {
        Color32::from_rgba_unmultiplied(0, 0, 0, 9)
    }
}

/// Paints a row container with subtle hover highlight and symmetric margins.
fn setting_row_frame<R>(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let bg_idx = ui.painter().add(egui::Shape::Noop);
    let mut inner = None;
    let frame_resp = Frame::new().inner_margin(margin(M, M)).show(ui, |ui| {
        inner = Some(add_contents(ui));
    });
    if ui.rect_contains_pointer(frame_resp.response.rect) {
        ui.painter().set(
            bg_idx,
            egui::Shape::rect_filled(
                frame_resp.response.rect,
                CornerRadius::same(RADIUS_SMALL),
                row_hover_fill(ui.visuals()),
            ),
        );
    }
    inner.expect("setting_row_frame closure always executes")
}

/// A grouped settings card that holds multiple [`setting_row`] entries
/// separated by [`setting_divider`] inside a single rounded container.
pub fn card_group(ui: &mut egui::Ui, content: impl FnOnce(&mut egui::Ui)) {
    let v = ui.visuals();
    Frame::new()
        .fill(v.faint_bg_color)
        .stroke(Stroke::new(1.0, v.widgets.noninteractive.bg_stroke.color))
        .corner_radius(CornerRadius::same(RADIUS_CARD))
        .inner_margin(Margin::same(XS as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            content(ui);
        });
}

/// One row inside a [`card_group`]: title and description on the left,
/// `control` on the right, vertically centered against the full row height.
pub fn setting_row(
    ui: &mut egui::Ui,
    title: &str,
    desc: &str,
    control: impl FnOnce(&mut egui::Ui),
) {
    setting_row_inner(ui, title, desc, control);
}

/// One row inside a [`card_group`] with custom left-hand content (such as
/// title + badges + multi-line description) and a vertically centered right
/// `control`.
pub fn setting_row_custom(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    left: impl FnOnce(&mut egui::Ui),
    control: impl FnOnce(&mut egui::Ui),
) {
    setting_row_frame(ui, |ui| {
        balanced_row(ui, id_salt, 44.0, left, control);
    });
}

/// A subtle horizontal hairline between two [`setting_row`] items in a [`card_group`].
pub fn setting_divider(ui: &mut egui::Ui) {
    let color = ui.visuals().widgets.noninteractive.bg_stroke.color;
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 1.0), egui::Sense::hover());
    let inset = M.min(width * 0.25);
    ui.painter().hline(
        (rect.left() + inset)..=(rect.right() - inset),
        rect.center().y,
        Stroke::new(1.0, color),
    );
}

/// A [`setting_row`] inside a [`card_group`] that shows or hides `content`
/// below it when clicked, with a chevron on the right. Starts closed; egui
/// remembers whether it is open by `id_salt`. It opens and closes over the
/// Ui's animation time, like [`toggle`].
pub fn disclosure_row(
    ui: &mut egui::Ui,
    id_salt: &str,
    title: &str,
    desc: &str,
    content: impl FnOnce(&mut egui::Ui),
) {
    let id = ui.make_persistent_id(id_salt);
    let open_id = id.with("open");
    let height_id = id.with("height");
    let mut open = ui
        .data_mut(|d| d.get_persisted::<bool>(open_id))
        .unwrap_or(false);
    let time = animation_time(ui, id);
    let openness = ui.ctx().animate_bool_with_time(id, open, time);
    let row = ui
        .scope(|ui| {
            setting_row(ui, title, desc, |ui| {
                let (rect, _) = ui.allocate_exact_size(Vec2::splat(20.0), egui::Sense::hover());
                // A ">" turning into a "v" as the section opens.
                let rot = egui::emath::Rot2::from_angle(openness * std::f32::consts::FRAC_PI_2);
                let c = rect.center();
                let points = [
                    Vec2::new(-2.5, -5.0),
                    Vec2::new(2.5, 0.0),
                    Vec2::new(-2.5, 5.0),
                ]
                .map(|p| c + rot * p);
                let color = ui.visuals().widgets.inactive.fg_stroke.color;
                ui.painter().line(points.to_vec(), Stroke::new(1.5, color));
            });
        })
        .response;
    let response = ui
        .interact(row.rect, id.with("row"), egui::Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    if response.clicked() {
        open = !open;
        ui.data_mut(|d| d.insert_persisted(open_id, open));
        ui.ctx().request_repaint();
    }
    if openness <= 0.0 {
        return;
    }
    let body = |ui: &mut egui::Ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        setting_divider(ui);
        content(ui);
        let height = ui.min_rect().height();
        ui.data_mut(|d| d.insert_temp(height_id, height));
    };
    if openness >= 1.0 {
        ui.scope(body);
        return;
    }
    // While animating, lay the body out in full and show its top part.
    let shown = ui
        .data(|d| d.get_temp::<f32>(height_id))
        .map_or(0.0, |h| (h * openness).round());
    let top = ui.cursor().min;
    let width = ui.available_width();
    let visible = egui::Rect::from_min_size(top, Vec2::new(width, shown));
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(egui::Rect::from_min_size(
                top,
                Vec2::new(width, f32::INFINITY),
            ))
            .layout(*ui.layout()),
    );
    child.set_clip_rect(ui.clip_rect().intersect(visible));
    body(&mut child);
    ui.advance_cursor_after_rect(visible);
}

/// Lays out a row with `left` content and a right-aligned `control`, keeping
/// top/bottom padding symmetrical and vertically centering the shorter side
/// against the full row height.
fn balanced_row(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    estimated_height: f32,
    left: impl FnOnce(&mut egui::Ui),
    control: impl FnOnce(&mut egui::Ui),
) -> (egui::Rect, egui::Rect, egui::Rect) {
    let row_id = ui.make_persistent_id((id_salt, ui.next_auto_id()));
    let interact_h = ui.spacing().interact_size.y;
    let (cached_row_h, cached_left_h, cached_ctrl_h) = ui
        .data(|d| d.get_temp::<(f32, f32, f32)>(row_id))
        .unwrap_or((estimated_height, estimated_height, interact_h));
    let mut text_rect = egui::Rect::NOTHING;
    let mut control_rect = egui::Rect::NOTHING;
    let mut left_content_h = 0.0f32;
    let mut ctrl_content_h = 0.0f32;
    let row_w = ui.available_width();
    let row_size = Vec2::new(row_w, cached_row_h);
    let ctrl_pad = ((cached_row_h - cached_ctrl_h).max(0.0) * 0.5).floor();
    let left_pad = ((cached_row_h - cached_left_h).max(0.0) * 0.5).floor();
    let outer = ui.allocate_ui_with_layout(
        row_size,
        egui::Layout::right_to_left(egui::Align::Min),
        |ui| {
            let max_ctrl_rect = ui.available_rect_before_wrap();
            ui.scope_builder(
                egui::UiBuilder::new()
                    .max_rect(max_ctrl_rect)
                    .layout(egui::Layout::top_down(egui::Align::RIGHT)),
                |ui| {
                    let prev_y = ui.spacing().item_spacing.y;
                    ui.spacing_mut().item_spacing.y = 0.0;
                    if ctrl_pad > 0.0 {
                        ui.add_space(ctrl_pad);
                    }
                    let mut inner_max = ui.available_rect_before_wrap();
                    inner_max.max.y = inner_max.min.y;
                    let inner = ui.scope_builder(
                        egui::UiBuilder::new()
                            .max_rect(inner_max)
                            .layout(egui::Layout::right_to_left(egui::Align::Center)),
                        |ui| {
                            ui.spacing_mut().item_spacing.y = prev_y;
                            control(ui);
                        },
                    );
                    control_rect = inner.response.rect;
                    ctrl_content_h = control_rect.height();
                },
            );
            ui.add_space(M);
            let text_width = ui.available_width().max(0.0);
            ui.allocate_ui_with_layout(
                Vec2::new(text_width, 0.0),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    ui.set_max_width(text_width);
                    let prev_y = ui.spacing().item_spacing.y;
                    ui.spacing_mut().item_spacing.y = 0.0;
                    if left_pad > 0.0 {
                        ui.add_space(left_pad);
                    }
                    let inner = ui.scope(|ui| {
                        ui.spacing_mut().item_spacing.y = prev_y;
                        ui.set_max_width(text_width);
                        left(ui);
                    });
                    text_rect = inner.response.rect;
                    left_content_h = text_rect.height();
                },
            );
        },
    );
    let actual_row_h = left_content_h.max(ctrl_content_h).max(interact_h);
    if (actual_row_h - cached_row_h).abs() > 0.5
        || (left_content_h - cached_left_h).abs() > 0.5
        || (ctrl_content_h - cached_ctrl_h).abs() > 0.5
    {
        ui.data_mut(|d| d.insert_temp(row_id, (actual_row_h, left_content_h, ctrl_content_h)));
        // Lay the frame out again with the measured heights before showing
        // it, so a newly opened page does not jump. egui may decline a
        // second pass; the repaint then corrects the next frame.
        ui.ctx().request_discard("setting row height changed");
        ui.ctx().request_repaint();
    }
    (text_rect, control_rect, outer.response.rect)
}

fn setting_row_inner(
    ui: &mut egui::Ui,
    title: &str,
    desc: &str,
    control: impl FnOnce(&mut egui::Ui),
) -> (egui::Rect, egui::Rect, egui::Rect) {
    let est = if desc.is_empty() { 24.0 } else { 44.0 };
    setting_row_frame(ui, |ui| {
        balanced_row(
            ui,
            ("setting_row", title),
            est,
            |ui| {
                ui.spacing_mut().item_spacing.y = XS;
                ui.label(RichText::new(title).size(15.5));
                if !desc.is_empty() {
                    ui.label(RichText::new(desc).small().weak());
                }
            },
            control,
        )
    })
}

fn card_inner(
    ui: &mut egui::Ui,
    title: &str,
    desc: &str,
    control: impl FnOnce(&mut egui::Ui),
) -> (egui::Rect, egui::Rect) {
    let est = if desc.is_empty() { 24.0 } else { 44.0 };
    let mut text_rect = egui::Rect::NOTHING;
    let frame_response = card_frame(ui).show(ui, |ui| {
        let (t, _, _) = balanced_row(
            ui,
            ("card", title),
            est,
            |ui| {
                ui.spacing_mut().item_spacing.y = XS;
                ui.label(RichText::new(title).size(15.5));
                if !desc.is_empty() {
                    ui.label(RichText::new(desc).small().weak());
                }
            },
            control,
        );
        text_rect = t;
    });
    (text_rect, frame_response.response.rect)
}

pub fn card_frame(ui: &egui::Ui) -> Frame {
    let v = ui.visuals();
    Frame::new()
        .fill(v.faint_bg_color)
        .stroke(Stroke::new(1.0, v.widgets.noninteractive.bg_stroke.color))
        .corner_radius(CornerRadius::same(RADIUS_CARD))
        .inner_margin(margin(L, L))
}

/// A page title.
pub fn title(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).size(26.0).strong());
}

/// A compact accent-filled button matching the active theme's accent color.
pub fn accent_button(ui: &egui::Ui, text: &str) -> egui::Button<'static> {
    let fill = accent_button_fill(ui.visuals().selection.bg_fill);
    egui::Button::new(RichText::new(text.to_owned()).color(Color32::WHITE)).fill(fill)
}

/// `accent`, darkened until white text on it is readable.
pub fn accent_button_fill(accent: Color32) -> Color32 {
    // White text needs at least 4.5:1 contrast. Find the lightest shade
    // along the accent-to-black ramp that meets it after sRGB rounding.
    const MAX_LUMINANCE: f32 = 1.05 / 4.5 - 0.05;
    if relative_luminance(accent) <= MAX_LUMINANCE {
        return accent;
    }
    let mut lower = 0;
    let mut upper = 255;
    while upper - lower > 1 {
        let middle = (lower + upper) / 2;
        let shade = Color32::BLACK.lerp_to_gamma(accent, middle as f32 / 255.0);
        if relative_luminance(shade) <= MAX_LUMINANCE {
            lower = middle;
        } else {
            upper = middle;
        }
    }
    Color32::BLACK.lerp_to_gamma(accent, lower as f32 / 255.0)
}

/// A primary (accent-filled) button matching the active theme's accent color.
pub fn primary_button(ui: &egui::Ui, text: &str) -> egui::Button<'static> {
    accent_button(ui, text).min_size(Vec2::new(120.0, 34.0))
}

#[cfg(test)]
mod tests {
    #[test]
    fn primary_font_vertical_offsets_follow_the_font_metrics() {
        assert_eq!(super::y_offset_factor_for("yugothic"), -0.05);
        assert_eq!(super::y_offset_factor_for("meiryo"), 0.25);
        assert_eq!(super::y_offset_factor_for("hiragino"), 0.25);
        assert_eq!(super::y_offset_factor_for("ja"), -0.15);
        assert_eq!(super::y_offset_factor_for("fontconfig-3"), 0.0);
    }

    #[test]
    fn fontconfig_keeps_multilingual_fallbacks_after_japanese() {
        let fonts = super::fontconfig_fonts(concat!(
            "/fonts/Arabic.ttf\t0\tar\n",
            "/fonts/CJK.ttc\t65538\ten|ja\n",
            "/fonts/CJK.ttc\t2\tja\n",
            "/fonts/CJK.ttc\t3\tko\n",
            "/fonts/Emoji.ttf\t0\t\n",
            "/fonts/Bitmap.pcf\t0\tth\n",
        ));
        assert_eq!(
            fonts
                .iter()
                .map(|(_, path, index, _)| (path.as_str(), *index))
                .collect::<Vec<_>>(),
            [
                ("/fonts/CJK.ttc", 2),
                ("/fonts/Arabic.ttf", 0),
                ("/fonts/CJK.ttc", 3),
                ("/fonts/Emoji.ttf", 0),
            ],
        );
    }

    #[test]
    fn fontconfig_weights_map_to_opentype() {
        assert_eq!(super::fontconfig_weight("80"), Some(400.0));
        assert_eq!(super::fontconfig_weight("200"), Some(700.0));
        assert_eq!(super::fontconfig_weight("0"), Some(100.0));
        assert_eq!(super::fontconfig_weight("90"), Some(450.0));
        // A whole variable font reports its range.
        assert_eq!(super::fontconfig_weight("[0 210]"), None);
        let fonts = super::fontconfig_fonts("/fonts/CJK-VF.ttc\t262144\tja\t80\n");
        assert_eq!(fonts[0].2, 0);
        assert_eq!(fonts[0].3, Some(400.0));
    }

    #[test]
    fn fontconfig_bold_uses_variable_font_instances() {
        let bold = super::fontconfig_bold("/fonts/CJK-VF.ttc\t458752\t200").unwrap();
        assert_eq!(
            (bold.1.as_str(), bold.2, bold.3),
            ("/fonts/CJK-VF.ttc", 0, Some(700.0))
        );
        let whole = super::fontconfig_bold("/fonts/CJK-VF.ttc\t0\t[0 210]").unwrap();
        assert_eq!(whole.3, Some(super::BOLD_WEIGHT));
        assert!(super::fontconfig_bold("").is_none());
    }

    /// Set `SWEET_UI_VARIABLE_FONT` to a variable font with a `wght` axis.
    #[test]
    fn variable_fonts_default_to_regular_weight() {
        let Some(path) = std::env::var_os("SWEET_UI_VARIABLE_FONT") else {
            return;
        };
        let data = egui::FontData::from_owned(std::fs::read(path).unwrap());
        let axis = data
            .variation_axes()
            .into_iter()
            .find(|axis| axis.tag.to_be_bytes() == *b"wght")
            .expect("the font has a wght axis");
        let regular = super::prepare_face(data.clone(), "ja", 0, None);
        let bold = super::prepare_face(data, "ja_bold", 0, Some(super::BOLD_WEIGHT));
        // An unset coordinate draws the axis default.
        let wght = |data: &egui::FontData| {
            data.tweak
                .coords
                .as_ref()
                .iter()
                .find(|(tag, _)| tag.to_be_bytes() == *b"wght")
                .map_or(axis.default, |c| c.1)
        };
        let expected = |weight: f32| weight.clamp(axis.range.min, axis.range.max);
        assert!((wght(&regular) - expected(400.0)).abs() <= 0.5);
        assert!((wght(&bold) - expected(super::BOLD_WEIGHT)).abs() <= 0.5);
    }

    #[cfg(windows)]
    #[test]
    fn settings_fonts_cover_multilingual_dictionary_entries() {
        let ctx = egui::Context::default();
        super::install_fonts(&ctx);
        let mut output = ctx.run_ui(Default::default(), |ui| {
            ui.ctx().fonts_mut(|fonts| {
                let font = egui::FontId::proportional(15.0);
                for sample in [
                    "闲鱼",
                    "臺灣",
                    "한글",
                    "😀",
                    "Tiếng Việt",
                    "Ελληνικά",
                    "Кириллица",
                    "العربية",
                    "עברית",
                    "हिन्दी",
                    "বাংলা",
                    "ไทย",
                    "ភាសាខ្មែរ",
                    "አማርኛ",
                ] {
                    assert!(
                        fonts.has_glyphs(&font, sample),
                        "Missing glyphs for {sample}"
                    );
                }
            });
        });
        output.textures_delta.clear();
    }

    use super::*;

    #[test]
    fn accent_buttons_keep_white_text_readable() {
        let dark_blue = Color32::from_rgb(26, 70, 140);
        assert_eq!(accent_button_fill(dark_blue), dark_blue);
        for accent in [
            Color32::from_rgb(255, 117, 198),
            Color32::YELLOW,
            Color32::WHITE,
        ] {
            let fill = accent_button_fill(accent);
            assert!(1.05 / (relative_luminance(fill) + 0.05) >= 4.5);
            assert_ne!(fill, Color32::BLACK);
            assert_ne!(fill, accent);
        }
    }

    #[test]
    fn card_text_does_not_overlap_wide_control() {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(620.0, 400.0),
            )),
            ..Default::default()
        };
        let mut control_rect = egui::Rect::NOTHING;
        let mut text_rect = egui::Rect::NOTHING;
        let mut card_rect = egui::Rect::NOTHING;
        let mut output = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let (t_rect, c_rect) = card_inner(
                    ui,
                    "候補のフォント",
                    "インストール済みのフォントを選びます。アプリを切り替えると候補ウィンドウに反映されます。",
                    |ui| {
                        let (rect, _) =
                            ui.allocate_exact_size(Vec2::new(220.0, 28.0), egui::Sense::hover());
                        control_rect = rect;
                    },
                );
                text_rect = t_rect;
                card_rect = c_rect;
            });
        });
        output.textures_delta.clear();
        assert!(control_rect.width() >= 220.0);
        // The title/description block stays within the card and to the left of the control.
        assert!(
            text_rect.left() >= card_rect.left(),
            "text_rect={text_rect:?} overflowed left of card_rect={card_rect:?}"
        );
        assert!(
            text_rect.right() <= control_rect.left(),
            "text_rect={text_rect:?} overlapped control_rect={control_rect:?}"
        );
        // The card stays compact instead of inheriting the full 400px panel height.
        assert!(
            card_rect.height() < 140.0,
            "card_rect stretched unexpectedly: {card_rect:?}"
        );
    }

    #[test]
    fn card_text_stays_inside_narrow_card() {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(320.0, 400.0),
            )),
            ..Default::default()
        };
        let mut control_rect = egui::Rect::NOTHING;
        let mut text_rect = egui::Rect::NOTHING;
        let mut card_rect = egui::Rect::NOTHING;
        let mut output = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let (t_rect, c_rect) =
                    card_inner(ui, "候補のフォント", "説明テキスト", |ui| {
                        let (rect, _) =
                            ui.allocate_exact_size(Vec2::new(220.0, 28.0), egui::Sense::hover());
                        control_rect = rect;
                    });
                text_rect = t_rect;
                card_rect = c_rect;
            });
        });
        output.textures_delta.clear();
        assert!(
            text_rect.left() >= card_rect.left(),
            "text_rect={text_rect:?} overflowed left of card_rect={card_rect:?}"
        );
        assert!(
            text_rect.right() <= control_rect.left(),
            "text_rect={text_rect:?} overlapped control_rect={control_rect:?}"
        );
    }

    #[test]
    fn setting_row_centers_control_vertically_with_symmetrical_top_bottom_padding() {
        let ctx = egui::Context::default();
        let mut text_rect = egui::Rect::NOTHING;
        let mut control_rect = egui::Rect::NOTHING;
        let mut row_rect = egui::Rect::NOTHING;
        // Run two frames so cached row height settles.
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(620.0, 400.0),
                )),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    card_group(ui, |ui| {
                        let (t, c, r) = setting_row_inner(
                            ui,
                            "英単語の判定",
                            "文の途中でもローマ字にならない英単語を変換します。",
                            |ui| {
                                let mut on = true;
                                toggle(ui, &mut on);
                            },
                        );
                        text_rect = t;
                        control_rect = c;
                        row_rect = r;
                    });
                });
            });
            output.textures_delta.clear();
        }
        // No mysterious extra space above the text: text starts at the top of the row.
        assert!(
            (text_rect.top() - row_rect.top()).abs() <= 1.0,
            "unexpected top gap: text_rect={text_rect:?}, row_rect={row_rect:?}"
        );
        // Right-hand toggle is vertically centered against the full row height.
        assert!(
            (control_rect.center().y - row_rect.center().y).abs() <= 1.5,
            "control not centered: control_rect={control_rect:?}, row_rect={row_rect:?}"
        );
        // No horizontal overlap.
        assert!(
            text_rect.right() <= control_rect.left(),
            "text_rect={text_rect:?} overlapped control_rect={control_rect:?}"
        );
    }

    #[test]
    fn fontconfig_weight_rejects_non_finite_and_margin_clamps() {
        assert_eq!(fontconfig_weight("inf"), None);
        assert_eq!(fontconfig_weight("-inf"), None);
        assert_eq!(fontconfig_weight("NaN"), None);
        assert_eq!(fontconfig_weight("80"), Some(400.0));

        let m = margin(999.9, -999.9);
        assert_eq!(m.left, i8::MAX);
        assert_eq!(m.top, i8::MIN);
        assert_eq!(margin(f32::NAN, f32::INFINITY), Margin::ZERO);
    }
}
