//! Theme picker: a small preview of the candidate window per theme, plus a
//! separate customizable user theme with background opacity and saved presets.

use sweet_engine::theme::{Colors, MIN_BG_ALPHA, Rgb, SavedUserTheme, sanitize_theme_name};
#[cfg(not(windows))]
use sweet_engine::theme::{MAX_PANEL_PADDING, MIN_PANEL_PADDING};
use sweet_engine::{Theme, UserTheme};
use sweet_ui::card_frame;
use sweet_ui::eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, RichText, Sense, Stroke, StrokeKind, Vec2, pos2,
    vec2,
};
use sweet_ui::metrics::{L, M, RADIUS_CARD, RADIUS_CONTROL, RADIUS_SMALL, S, XS};

/// The smallest theme tile; tiles grow to fill each row of the gallery.
const TILE: Vec2 = Vec2::new(176.0, 150.0);

/// How many minimum-width tiles fit in `available`.
fn tile_columns(available: f32) -> usize {
    (((available + M) / (TILE.x + M)).floor() as usize).max(1)
}

/// The width of theme tiles that fill rows of `available` width evenly.
fn tile_width(available: f32) -> f32 {
    let columns = tile_columns(available) as f32;
    // Stay just under the row width, so rounding never wraps a tile.
    ((available - M * (columns - 1.0)) / columns - 0.5)
        .floor()
        .max(TILE.x)
}

fn c32(v: Rgb) -> Color32 {
    Color32::from_rgb(v.0, v.1, v.2)
}

/// Which theme files changed during a frame.
#[derive(Default)]
pub struct ThemeChange {
    pub theme_selected: bool,
    pub user_theme_edited: bool,
    pub saved_themes_changed: bool,
}

impl ThemeChange {
    pub fn any(&self) -> bool {
        self.theme_selected || self.user_theme_edited
    }
}

/// Draws the built-in theme gallery and the separate user theme editor.
pub fn ui(
    ui: &mut egui::Ui,
    current: &mut Theme,
    user_theme: &mut UserTheme,
    saved_themes: &mut Vec<SavedUserTheme>,
    saved_themes_error: Option<&str>,
    save_name: &mut String,
) -> ThemeChange {
    let mut change = ThemeChange::default();
    let sys_light = crate::appearance::system_light(ui);
    card_frame(ui).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(RichText::new("候補ウィンドウのテーマ").size(15.5));
        #[cfg(windows)]
        let note = "変換候補と入力モード表示の色を選びます。デフォルトは Windows のライト/ダークとアクセントカラーに合わせます。";
        #[cfg(not(windows))]
        let note = "fcitx5 の候補ウィンドウのテーマとして書き込みます (ほかの入力メソッドにも使われます)。デフォルトはデスクトップのライト/ダークに合わせます。";
        ui.label(RichText::new(note).small().weak());
        ui.add_space(4.0);
        let tile_w = tile_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(M, M);
            for t in Theme::BUILTINS {
                let colors = t.colors(sys_light);
                let name = if t == Theme::Default { "デフォルト" } else { t.label() };
                if tile(ui, tile_w, name, t.label(), colors, *current == t).clicked()
                    && *current != t
                {
                    *current = t;
                    change.theme_selected = true;
                }
            }
        });
    });

    ui.add_space(4.0);

    // Separate User Theme card.
    card_frame(ui).show(ui, |ui| {
        let card_w = ui.available_width();
        ui.set_width(card_w);
        ui.horizontal(|ui| {
            ui.label(RichText::new("ユーザーテーマ").size(15.5));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if *current == Theme::Custom {
                    let fill = sweet_ui::accent_button_fill(ui.visuals().selection.bg_fill);
                    sweet_ui::badge(ui, "使用中", fill, Color32::WHITE);
                } else if ui
                    .add(sweet_ui::accent_button(ui, "ユーザーテーマを使う"))
                    .clicked()
                {
                    *current = Theme::Custom;
                    change.theme_selected = true;
                }
            });
        });
        ui.label(
            RichText::new(
                "既存テーマとは別に、色や背景の透過度を自由に設定して保存できます。",
            )
            .small()
            .weak(),
        );
        ui.add_space(M);

        let mut edited = false;
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing = vec2(L, S);
            let colors = user_theme.colors();
            if tile(
                ui,
                tile_width(ui.available_width()),
                "ユーザーテーマ",
                "ユーザーテーマ (背景透過・カスタム配色)",
                colors,
                *current == Theme::Custom,
            )
            .clicked()
                && *current != Theme::Custom
            {
                *current = Theme::Custom;
                change.theme_selected = true;
            }

            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing = vec2(S, S);
                ui.spacing_mut().slider_width = 180.0;

                ui.horizontal_wrapped(|ui| {
                    sweet_ui::dropdown(ui, "user_theme_preset", "既存テーマからコピー")
                        .show_ui(ui, |ui| {
                            for preset in Theme::BUILTINS {
                                if ui.selectable_label(false, preset.label()).clicked() {
                                    let keep_alpha = user_theme.bg_alpha;
                                    let keep_acrylic = user_theme.acrylic;
                                    let keep_blur = user_theme.acrylic_blur;
                                    *user_theme = UserTheme::from_colors(preset.colors(sys_light));
                                    user_theme.bg_alpha = keep_alpha;
                                    user_theme.acrylic = keep_acrylic;
                                    user_theme.acrylic_blur = keep_blur;
                                    edited = true;
                                }
                            }
                        });
                    if ui.button("初期値に戻す").clicked() {
                        *user_theme = UserTheme::default();
                        edited = true;
                    }
                });

                #[cfg(windows)]
                {
                    ui.horizontal(|ui| {
                        ui.label("アクリルエフェクトを使う");
                        let toggle = sweet_ui::toggle(ui, &mut user_theme.acrylic);
                        edited |= crate::appearance::tooltip(
                            ui,
                            toggle,
                            "Windows 11 22H2以降で、背景の不透明度が100%未満のときに適用されます。",
                        )
                        .changed();
                    });
                }

                #[cfg(windows)]
                if user_theme.acrylic {
                    use sweet_engine::theme::AcrylicBlur;

                    let previous = user_theme.acrylic_blur;
                    let choices = [
                        (AcrylicBlur::Fine, "細かい"),
                        (AcrylicBlur::Standard, "標準"),
                        (AcrylicBlur::Coarse, "粗い"),
                    ];
                    ui.horizontal(|ui| {
                        ui.label("ぼかしの粒度");
                        sweet_ui::segmented(ui, &mut user_theme.acrylic_blur, &choices);
                    });
                    edited |= user_theme.acrylic_blur != previous;
                }

                egui::Grid::new("user_theme_sliders")
                    .num_columns(2)
                    .spacing(vec2(14.0, 8.0))
                    .show(ui, |ui| {
                        let mut bg_pct =
                            (user_theme.bg_alpha.clamp(MIN_BG_ALPHA, 1.0) * 100.0).round() as u32;
                        ui.label("背景の不透明度");
                        let bg_resp = sweet_ui::slider(
                            ui,
                            egui::Slider::new(&mut bg_pct, (MIN_BG_ALPHA * 100.0) as u32..=100)
                                .suffix("%"),
                        );
                        if bg_resp.changed() {
                            user_theme.bg_alpha = (bg_pct as f32 / 100.0).clamp(MIN_BG_ALPHA, 1.0);
                        }
                        if bg_resp.drag_stopped() || (bg_resp.changed() && !bg_resp.dragged()) {
                            edited = true;
                        }
                        ui.end_row();

                        let mut hover_pct =
                            (user_theme.hover_alpha.clamp(0.0, 0.5) * 100.0).round() as u32;
                        ui.label("選択行の不透明度");
                        let hover_resp =
                            sweet_ui::slider(ui, egui::Slider::new(&mut hover_pct, 0..=50).suffix("%"));
                        if hover_resp.changed() {
                            user_theme.hover_alpha = (hover_pct as f32 / 100.0).clamp(0.0, 0.5);
                        }
                        if hover_resp.drag_stopped()
                            || (hover_resp.changed() && !hover_resp.dragged())
                        {
                            edited = true;
                        }
                        ui.end_row();

                        #[cfg(not(windows))]
                        {
                            let mut pad = user_theme
                                .panel_padding
                                .clamp(MIN_PANEL_PADDING, MAX_PANEL_PADDING);
                            ui.label("パネルの余白");
                            let pad_resp = sweet_ui::slider(
                                ui,
                                egui::Slider::new(&mut pad, MIN_PANEL_PADDING..=MAX_PANEL_PADDING)
                                    .suffix("px"),
                            );
                            if pad_resp.changed() {
                                user_theme.panel_padding = pad;
                            }
                            if pad_resp.drag_stopped()
                                || (pad_resp.changed() && !pad_resp.dragged())
                            {
                                edited = true;
                            }
                            ui.end_row();
                        }
                    });

                ui.add_space(XS);
                let mut color_changed = false;
                egui::Grid::new("user_theme_colors")
                    .num_columns(2)
                    .spacing(vec2(24.0, 8.0))
                    .show(ui, |ui| {
                        color_changed |= color_field(ui, "背景", &mut user_theme.bg);
                        color_changed |= color_field(ui, "文字", &mut user_theme.text);
                        ui.end_row();
                        color_changed |= color_field(ui, "補助文字", &mut user_theme.sub);
                        color_changed |= color_field(ui, "アクセント", &mut user_theme.accent);
                        ui.end_row();
                        color_changed |= color_field(ui, "枠線", &mut user_theme.border);
                        color_changed |= color_field(ui, "選択行", &mut user_theme.hover);
                        ui.end_row();
                    });
                let color_dirty_id = egui::Id::unique("sweet_user_theme_color_dirty");
                let mut color_dirty = ui
                    .ctx()
                    .data(|d| d.get_temp::<bool>(color_dirty_id).unwrap_or(false));
                if color_changed {
                    color_dirty = true;
                }
                let pointer_down = ui.input(|i| i.pointer.any_down());
                if color_dirty && !pointer_down {
                    edited = true;
                    color_dirty = false;
                }
                ui.ctx()
                    .data_mut(|d| d.insert_temp(color_dirty_id, color_dirty));

                ui.add_space(4.0);
                if let Some(err) = saved_themes_error {
                    ui.label(
                        RichText::new(format!(
                            "保存済みテーマを読み込めませんでした ({err})。保護のため保存を無効にしています。"
                        ))
                        .small()
                        .color(ui.visuals().error_fg_color),
                    );
                } else {
                    ui.horizontal(|ui| {
                        let field_w = (ui.available_width() - 90.0).clamp(240.0, 360.0);
                        ui.add(
                            egui::TextEdit::singleline(save_name)
                                .hint_text("テーマ名を入力")
                                .desired_width(field_w),
                        );
                        let clean_name = sanitize_theme_name(save_name);
                        if ui
                            .add_enabled(!clean_name.is_empty(), sweet_ui::accent_button(ui, "保存"))
                            .clicked()
                        {
                            if let Some(existing) =
                                saved_themes.iter_mut().find(|t| t.name == clean_name)
                            {
                                existing.theme = *user_theme;
                            } else {
                                saved_themes.push(SavedUserTheme {
                                    name: clean_name,
                                    theme: *user_theme,
                                });
                            }
                            change.saved_themes_changed = true;
                        }
                    });
                }
            });
        });

        if !saved_themes.is_empty() {
            ui.add_space(M);
            ui.separator();
            ui.add_space(S);
            ui.label(RichText::new("保存したユーザーテーマ").size(14.5));
            ui.add_space(S);
            let mut remove_idx = None;
            // Lay the tiles out in explicit rows: a `ui.vertical` group
            // inside `horizontal_wrapped` never wraps, so with enough saved
            // themes the row (and the card and scroll area around it) grows
            // past the page width instead of flowing onto a second row.
            let available = ui.available_width();
            let tile_w = tile_width(available);
            let columns = tile_columns(available);
            for (row, chunk) in saved_themes.chunks(columns).enumerate() {
                if row > 0 {
                    ui.add_space(M);
                }
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing = vec2(M, M);
                    for (j, saved) in chunk.iter().enumerate() {
                        let i = row * columns + j;
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing = vec2(XS, XS);
                            let is_active = *current == Theme::Custom && saved.theme == *user_theme;
                            if tile(
                                ui,
                                tile_w,
                                &saved.name,
                                &saved.name,
                                saved.theme.colors(),
                                is_active,
                            )
                            .clicked()
                            {
                                *user_theme = saved.theme;
                                *save_name = saved.name.clone();
                                edited = true;
                            }
                            if ui
                                .add_sized(
                                    [tile_w, 24.0],
                                    egui::Button::new(RichText::new("削除").small()),
                                )
                                .clicked()
                            {
                                remove_idx = Some(i);
                            }
                        });
                    }
                });
            }
            if let Some(i) = remove_idx {
                saved_themes.remove(i);
                change.saved_themes_changed = true;
            }
        }

        if edited {
            change.user_theme_edited = true;
            if *current != Theme::Custom {
                *current = Theme::Custom;
                change.theme_selected = true;
            }
        }
    });

    change
}

fn color_field(ui: &mut egui::Ui, label: &str, rgb: &mut [u8; 3]) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = S;
        ui.allocate_ui_with_layout(
            vec2(72.0, 22.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.label(label);
            },
        );
        changed = ui.color_edit_button_srgb(rgb).changed();
        let hex = format!("#{:02x}{:02x}{:02x}", rgb[0], rgb[1], rgb[2]);
        ui.label(RichText::new(hex).small().weak().monospace());
    });
    changed
}

/// The outline of `rect` with corners of `radius`, clockwise from the top left.
fn rounded_outline(rect: egui::Rect, radius: f32) -> Vec<egui::Pos2> {
    const STEPS: usize = 6;
    let corners = [
        (pos2(rect.right() - radius, rect.top() + radius), -90.0f32),
        (pos2(rect.right() - radius, rect.bottom() - radius), 0.0),
        (pos2(rect.left() + radius, rect.bottom() - radius), 90.0),
        (pos2(rect.left() + radius, rect.top() + radius), 180.0),
    ];
    let mut points = Vec::with_capacity(4 * (STEPS + 1));
    for (center, start) in corners {
        for step in 0..=STEPS {
            let angle = (start + 90.0 * step as f32 / STEPS as f32).to_radians();
            points.push(center + radius * vec2(angle.cos(), angle.sin()));
        }
    }
    points
}

/// Clips the convex polygon `subject` to the convex polygon `clip`; both wind
/// clockwise on screen (y down).
fn clip_convex(subject: &[egui::Pos2], clip: &[egui::Pos2]) -> Vec<egui::Pos2> {
    let mut output = subject.to_vec();
    for (i, &a) in clip.iter().enumerate() {
        let b = clip[(i + 1) % clip.len()];
        let inside = |p: egui::Pos2| (b - a).x * (p - a).y - (b - a).y * (p - a).x >= 0.0;
        let input = std::mem::take(&mut output);
        for (j, &p) in input.iter().enumerate() {
            let q = input[(j + 1) % input.len()];
            let (p_in, q_in) = (inside(p), inside(q));
            if p_in {
                output.push(p);
            }
            if p_in != q_in {
                let d = q - p;
                let e = b - a;
                let denom = e.x * d.y - e.y * d.x;
                if denom != 0.0 {
                    let t = (e.x * (a - p).y - e.y * (a - p).x) / denom;
                    output.push(p + d * t);
                }
            }
        }
        if output.is_empty() {
            break;
        }
    }
    output
}

fn tile(
    ui: &mut egui::Ui,
    width: f32,
    name: &str,
    hover_text: &str,
    c: Colors,
    selected: bool,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(width, TILE.y), Sense::click());
    let visuals = ui.visuals();
    let accent_ui = visuals.selection.bg_fill;
    let outline = if selected {
        Stroke::new(2.0, accent_ui)
    } else if response.hovered() {
        Stroke::new(1.0, visuals.widgets.hovered.bg_stroke.color)
    } else {
        Stroke::new(1.0, visuals.widgets.noninteractive.bg_stroke.color)
    };
    let label_color = visuals.text_color();
    let painter = ui.painter_at(rect);
    painter.rect(
        rect,
        CornerRadius::same(RADIUS_CARD),
        visuals.extreme_bg_color,
        outline,
        StrokeKind::Inside,
    );

    // Mini candidate window.
    let win = egui::Rect::from_min_size(rect.min + vec2(14.0, 12.0), vec2(width - 28.0, 98.0));
    let bg_alpha = c.bg_alpha.clamp(MIN_BG_ALPHA, 1.0);
    if bg_alpha < 0.99 {
        // Subtle checkerboard behind translucent previews so opacity is visible.
        let cell = 10.0;
        let radius = RADIUS_CONTROL as f32;
        let light_sq = Color32::from_gray(165);
        let dark_sq = Color32::from_gray(120);
        let cols = (win.width() / cell).ceil() as usize;
        let rows = (win.height() / cell).ceil() as usize;
        // Clip only squares that touch a rounded corner; paint interior ones directly.
        let mut outline = None;
        for row in 0..rows {
            for col in 0..cols {
                let min = pos2(
                    win.left() + col as f32 * cell,
                    win.top() + row as f32 * cell,
                );
                let max = pos2(
                    (min.x + cell).min(win.right()),
                    (min.y + cell).min(win.bottom()),
                );
                let sq_color = if (row + col) % 2 == 0 {
                    light_sq
                } else {
                    dark_sq
                };
                let near_x = min.x < win.left() + radius || max.x > win.right() - radius;
                let near_y = min.y < win.top() + radius || max.y > win.bottom() - radius;
                if near_x && near_y {
                    let clip = outline.get_or_insert_with(|| rounded_outline(win, radius));
                    let square = [min, pos2(max.x, min.y), max, pos2(min.x, max.y)];
                    let clipped = clip_convex(&square, clip);
                    if clipped.len() >= 3 {
                        painter.add(egui::Shape::convex_polygon(clipped, sq_color, Stroke::NONE));
                    }
                } else {
                    painter.rect_filled(egui::Rect::from_min_max(min, max), 0.0, sq_color);
                }
            }
        }
    }
    let bg_fill =
        Color32::from_rgba_unmultiplied(c.bg.0, c.bg.1, c.bg.2, (bg_alpha * 255.0).round() as u8);
    painter.rect(
        win,
        CornerRadius::same(RADIUS_CONTROL),
        bg_fill,
        Stroke::new(1.0, c32(c.border)),
        StrokeKind::Inside,
    );
    let accent = c
        .accent
        .map(c32)
        .unwrap_or_else(|| crate::appearance::system_accent(c.dark));
    let row_h = 26.0;
    for (i, word) in ["今日", "京", "強"].iter().enumerate() {
        let top = win.top() + 4.0 + i as f32 * row_h;
        if i == 0 {
            let pill = egui::Rect::from_min_max(
                pos2(win.left() + 4.0, top + 2.0),
                pos2(win.right() - 4.0, top + row_h - 2.0),
            );
            let h = c.hover;
            let a = (c.hover_alpha * 255.0).round() as u8;
            painter.rect_filled(
                pill,
                CornerRadius::same(RADIUS_SMALL),
                Color32::from_rgba_unmultiplied(h.0, h.1, h.2, a),
            );
            let bar = egui::Rect::from_min_max(
                pos2(win.left() + 7.0, top + 8.0),
                pos2(win.left() + 10.0, top + row_h - 8.0),
            );
            painter.rect_filled(bar, CornerRadius::same(1), accent);
        }
        let y = top + row_h / 2.0;
        painter.text(
            pos2(win.left() + 18.0, y),
            Align2::LEFT_CENTER,
            (i + 1).to_string(),
            FontId::proportional(11.0),
            c32(c.sub),
        );
        painter.text(
            pos2(win.left() + 34.0, y),
            Align2::LEFT_CENTER,
            *word,
            FontId::proportional(14.0),
            c32(c.text),
        );
    }
    painter.text(
        pos2(win.right() - 8.0, win.bottom() - 9.0),
        Align2::RIGHT_CENTER,
        "1 / 3",
        FontId::proportional(10.0),
        c32(c.sub),
    );

    painter.text(
        pos2(rect.center().x, rect.bottom() - 20.0),
        Align2::CENTER_CENTER,
        name,
        FontId::proportional(14.0),
        label_color,
    );
    if hover_text == name {
        response
    } else {
        crate::appearance::tooltip(ui, response, hover_text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkerboard_squares_stay_inside_rounded_corners() {
        let win = egui::Rect::from_min_size(pos2(0.0, 0.0), vec2(100.0, 50.0));
        let outline = rounded_outline(win, 6.0);
        let square = |x: f32, y: f32| {
            [
                pos2(x, y),
                pos2(x + 10.0, y),
                pos2(x + 10.0, y + 10.0),
                pos2(x, y + 10.0),
            ]
        };
        // A square away from the corners is kept whole.
        assert_eq!(
            clip_convex(&square(40.0, 20.0), &outline),
            square(40.0, 20.0).to_vec()
        );
        // A corner square loses its corner but keeps the rest.
        let corner = clip_convex(&square(0.0, 0.0), &outline);
        assert!(corner.len() > 4);
        assert!(
            corner
                .iter()
                .all(|p| p.distance(pos2(6.0, 6.0)) <= 6.01 || p.x >= 6.0 || p.y >= 6.0)
        );
        assert!(!corner.contains(&pos2(0.0, 0.0)));
    }
}
