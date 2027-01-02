//! A theme bundle: the display theme, the current user theme and the saved
//! presets in one text file, for export and import.
//!
//! The file uses the same `key = value` lines as `config.txt`, split into
//! bracketed sections:
//!
//! ```text
//! format_version = 1
//!
//! [display]
//! theme = default
//! candidate_corner_radius = 8
//! ...
//!
//! [user_theme]
//! bg = #1e2028
//! ...
//!
//! [preset:WindowsLike]
//! bg = #1e2028
//! ...
//! ```
//!
//! Values are read with the same rules as `config.txt` and `user_theme.txt`,
//! so out-of-range numbers are clamped. Unknown sections and keys are ignored.
//! A missing `[display]` or `[user_theme]` section leaves that part unchanged
//! on import. Presets are added to the saved list; a name that already exists
//! gets a number suffix instead of replacing the saved preset.

use crate::theme::{SavedUserTheme, sanitize_theme_name};
use crate::{Options, UserTheme};

/// The version written by [`export_text`]. A file with any other version is refused.
pub const FORMAT_VERSION: u32 = 1;

/// Largest bundle accepted on import and written on export.
pub const MAX_BUNDLE_BYTES: usize = 8 * 1024 * 1024;

/// What a bundle holds. `None` means the bundle has no such section.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ThemeBundle {
    pub display: Option<Options>,
    pub user_theme: Option<UserTheme>,
    pub presets: Vec<SavedUserTheme>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BundleError {
    /// The file has no `format_version` line before its first section.
    MissingVersion,
    /// The file was written in a format this build does not read.
    UnsupportedVersion(u32),
    /// The file is larger than [`MAX_BUNDLE_BYTES`].
    TooLarge,
}

impl std::fmt::Display for BundleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingVersion => write!(f, "the theme file has no format_version"),
            Self::UnsupportedVersion(v) => {
                write!(
                    f,
                    "the theme file uses format_version {v}, which this version cannot read"
                )
            }
            Self::TooLarge => write!(f, "the theme file is too large"),
        }
    }
}

impl std::error::Error for BundleError {}

/// Which parts of a bundle to write or read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    /// The look: the candidate window's shape and the user theme.
    pub appearance: bool,
    /// The saved presets.
    pub presets: bool,
}

impl Default for Selection {
    fn default() -> Self {
        Self {
            appearance: true,
            presets: true,
        }
    }
}

impl ThemeBundle {
    /// Drops the parts that are not selected.
    pub fn keep_only(&mut self, selection: Selection) {
        if !selection.appearance {
            self.display = None;
            self.user_theme = None;
        }
        if !selection.presets {
            self.presets.clear();
        }
    }
}

/// Writes a bundle as TOML (`theme.toml`). Presets with an empty name are skipped.
pub fn export_text(bundle: &ThemeBundle) -> String {
    let mut root = toml::Table::new();
    root.insert(
        "format_version".into(),
        toml::Value::Integer(i64::from(FORMAT_VERSION)),
    );
    if let Some(display) = &bundle.display {
        root.insert(
            "display".into(),
            toml::Value::Table(crate::config_toml::display_to_table(display)),
        );
    }
    if let Some(user_theme) = &bundle.user_theme {
        root.insert(
            "user_theme".into(),
            toml::Value::Table(crate::config_toml::user_theme_to_table(user_theme)),
        );
    }
    let presets = crate::config_toml::saved_user_themes_to_value(&bundle.presets);
    if presets.as_array().is_some_and(|a| !a.is_empty()) {
        root.insert("presets".into(), presets);
    }
    toml::to_string_pretty(&root).unwrap_or_else(|_| format!("format_version = {FORMAT_VERSION}\n"))
}

/// Reads a bundle (`theme.toml` or legacy `theme.txt`). Fails only when the
/// file is too large or its version is missing or unsupported; all other
/// problems are handled by ignoring them.
pub fn parse(text: &str) -> Result<ThemeBundle, BundleError> {
    if text.len() > MAX_BUNDLE_BYTES {
        return Err(BundleError::TooLarge);
    }
    if let Ok(table) = toml::from_str::<toml::Table>(text) {
        return parse_toml_bundle(&table);
    }
    parse_legacy_bundle(text)
}

fn parse_toml_bundle(table: &toml::Table) -> Result<ThemeBundle, BundleError> {
    let version = table
        .get("format_version")
        .and_then(toml::Value::as_integer)
        .and_then(|v| u32::try_from(v).ok())
        .ok_or(BundleError::MissingVersion)?;
    if version != FORMAT_VERSION {
        return Err(BundleError::UnsupportedVersion(version));
    }
    let mut bundle = ThemeBundle::default();
    if let Some(display) = table.get("display").and_then(toml::Value::as_table) {
        bundle.display = Some(crate::config_toml::options_from_table(display));
    }
    if let Some(user_theme) = table.get("user_theme").and_then(toml::Value::as_table) {
        bundle.user_theme = Some(crate::config_toml::user_theme_from_table(user_theme));
    }
    if let Some(presets) = table.get("presets") {
        bundle.presets = crate::config_toml::saved_user_themes_from_value(presets);
    }
    Ok(bundle)
}

fn parse_legacy_bundle(text: &str) -> Result<ThemeBundle, BundleError> {
    let mut version = None;
    let mut sections: Vec<(String, String)> = Vec::new();
    let mut current: Option<(String, String)> = None;

    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(name) = trimmed
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            if let Some(section) = current.take() {
                sections.push(section);
            }
            current = Some((name.trim().to_string(), String::new()));
            continue;
        }
        match current.as_mut() {
            Some((_, body)) => {
                body.push_str(line);
                body.push('\n');
            }
            None => {
                if let Some((key, value)) = trimmed.split_once('=')
                    && key.trim() == "format_version"
                {
                    version = value.trim().parse::<u32>().ok();
                }
            }
        }
    }
    if let Some(section) = current.take() {
        sections.push(section);
    }

    let version = version.ok_or(BundleError::MissingVersion)?;
    if version != FORMAT_VERSION {
        return Err(BundleError::UnsupportedVersion(version));
    }

    let mut bundle = ThemeBundle::default();
    for (name, body) in sections {
        if name == "display" {
            bundle.display = Some(Options::parse(&body));
        } else if name == "user_theme" {
            bundle.user_theme = Some(UserTheme::parse(&body));
        } else if let Some(raw) = name.strip_prefix("preset:") {
            let name = sanitize_theme_name(raw);
            if !name.is_empty() {
                bundle.presets.push(SavedUserTheme {
                    name,
                    theme: UserTheme::parse(&body),
                });
            }
        }
        // Any other section is from a newer or different file and is ignored.
    }
    Ok(bundle)
}

/// What an import did to the saved presets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ImportSummary {
    /// Presets added to the saved list.
    pub presets_added: usize,
    /// Presets left out because the saved list already has the same settings.
    pub presets_skipped: usize,
}

/// Adds `incoming` presets after `existing`. A preset whose settings are the
/// same as a saved one is not copied, whatever its name. A name that is
/// already taken gets a number suffix such as "Name (2)".
pub fn merge_presets(
    existing: &[SavedUserTheme],
    incoming: &[SavedUserTheme],
) -> (Vec<SavedUserTheme>, ImportSummary) {
    use std::collections::{HashMap, HashSet};

    let mut out = existing.to_vec();
    // Settings already saved, keyed by their text so duplicates are found in one lookup.
    let mut seen: HashSet<String> = out.iter().map(|saved| saved.theme.to_text()).collect();
    let mut taken: HashSet<String> = out.iter().map(|saved| saved.name.clone()).collect();
    // The next suffix to try for each base name, so repeated names stay linear.
    let mut next_suffix: HashMap<String, u32> = HashMap::new();
    let mut summary = ImportSummary::default();

    for preset in incoming {
        if !seen.insert(preset.theme.to_text()) {
            summary.presets_skipped += 1;
            continue;
        }
        let base = preset.name.clone();
        let name = if taken.contains(&base) {
            let n = next_suffix.entry(base.clone()).or_insert(2);
            loop {
                let candidate = format!("{base} ({n})");
                *n += 1;
                if !taken.contains(&candidate) {
                    break candidate;
                }
            }
        } else {
            base
        };
        taken.insert(name.clone());
        out.push(SavedUserTheme {
            name,
            theme: preset.theme,
        });
        summary.presets_added += 1;
    }
    (out, summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_display() -> Options {
        Options {
            theme: crate::Theme::Dark,
            window_fade: false,
            gaming_mode: true,
            candidate_corner_radius: 12,
            candidate_border_width: 20,
            candidate_shadow: 50,
            candidate_gaming_border_width: 25,
            candidate_row_gap: 45,
            candidate_separator: true,
            candidate_segment_preview: true,
            candidate_number_label_style: crate::CandidateNumberLabelStyle::Circled,
            candidate_font_weight: crate::CandidateFontWeight::Bold,
            candidate_accent_bar: false,
            candidate_accent_bar_width: 45,
            candidate_reading_size: 150,
            candidate_reading_color: crate::ReadingColor::Accent,
            candidate_highlight_slide: false,
            candidate_rainbow_speed: 250,
            candidate_appearance_animation: crate::AppearanceAnimation::Grow,
            candidate_background_gradient: true,
            candidate_background_gradient_color: [0x11, 0x22, 0x33],
            candidate_background_gradient_direction: crate::GradientDirection::Horizontal,
            candidate_selection_gradient: true,
            candidate_selection_gradient_color: [0x44, 0x55, 0x66],
            candidate_selection_gradient_direction: crate::GradientDirection::Diagonal,
            candidate_gaming_direction: crate::GradientDirection::Vertical,
            candidate_gaming_custom_colors: true,
            candidate_gaming_colors: [[1, 2, 3], [4, 5, 6], [7, 8, 9], [10, 11, 12]],
            candidate_supplement_show: false,
            candidate_supplement_size: 150,
            candidate_supplement_color: crate::ReadingColor::Accent,
            candidate_preedit_underline_color: crate::ReadingColor::Text,
            candidate_preedit_underline_width: 250,
            candidate_page_indicator_position: crate::PageIndicatorPosition::TopLeft,
            candidate_page_indicator_style: crate::PageIndicatorStyle::Count,
            candidate_text_shadow: 120,
            candidate_text_outline_width: 15,
            candidate_background_blur: false,
            candidate_background_image_fit: crate::BackgroundImageFit::Contain,
            candidate_background_image_opacity: 60,
            candidate_scrollbar_show: true,
            candidate_scrollbar_width: 80,
            ..Options::default()
        }
    }

    fn preset(name: &str, theme: UserTheme) -> SavedUserTheme {
        SavedUserTheme {
            name: name.to_string(),
            theme,
        }
    }

    #[test]
    fn bundle_round_trips() {
        let bundle = ThemeBundle {
            display: Some(sample_display()),
            user_theme: Some(UserTheme::default()),
            presets: vec![preset("Mine", UserTheme::default())],
        };
        let parsed = parse(&export_text(&bundle)).expect("parses");
        assert_eq!(parsed, bundle);
    }

    #[test]
    fn export_omits_behaviour_settings_and_background_image() {
        // `candidate_page_size`, `candidate_max_width` and
        // `candidate_columns` are behaviour, and `background_image` is a
        // local path: none of them belong in a shared theme file.
        let bundle = ThemeBundle {
            display: Some(Options {
                candidate_page_size: 3,
                candidate_max_width: 800,
                candidate_columns: 4,
                ..sample_display()
            }),
            ..ThemeBundle::default()
        };
        let text = export_text(&bundle);
        for key in [
            "candidate_page_size",
            "candidate_max_width",
            "candidate_columns",
            "background_image",
        ] {
            assert!(
                !text.contains(&format!("{key} =")),
                "{key} leaked into the bundle:\n{text}"
            );
        }
        // The display fields do round-trip.
        let parsed = parse(&text).expect("parses").display.expect("has display");
        assert!(!parsed.candidate_highlight_slide);
        assert_eq!(parsed.candidate_gaming_colors[3], [10, 11, 12]);
        assert_eq!(
            parsed.candidate_page_size,
            Options::default().candidate_page_size
        );
    }

    #[test]
    fn missing_sections_stay_none() {
        let parsed = parse("format_version = 1\n").expect("parses");
        assert_eq!(parsed, ThemeBundle::default());
    }

    #[test]
    fn refuses_missing_or_newer_version() {
        assert_eq!(parse("[display]\n"), Err(BundleError::MissingVersion));
        assert_eq!(
            parse("format_version = 2\n"),
            Err(BundleError::UnsupportedVersion(2))
        );
    }

    #[test]
    fn clamps_out_of_range_values_and_ignores_unknown_keys() {
        let text = "format_version = 1\n\n[display]\ncandidate_corner_radius = 99\n\
                    candidate_border_width = 0\nsomething_new = 5\n";
        let display = parse(text).expect("parses").display.expect("has display");
        assert_eq!(display.candidate_corner_radius, 16);
        assert_eq!(display.candidate_border_width, 5);
    }

    #[test]
    fn ignores_unknown_sections_and_skips_empty_preset_names() {
        let text = "format_version = 1\n[future]\nx = 1\n[preset:]\nbg = #000000\n\
                    [preset:Ok]\nbg = #ffffff\n";
        let parsed = parse(text).expect("parses");
        assert_eq!(parsed.presets.len(), 1);
        assert_eq!(parsed.presets[0].name, "Ok");
    }

    #[test]
    fn different_settings_with_a_taken_name_get_a_suffix() {
        let saved = vec![preset("Mine", UserTheme::default())];
        let changed = UserTheme {
            bg: [1, 2, 3],
            ..UserTheme::default()
        };
        let (merged, summary) = merge_presets(&saved, &[preset("Mine", changed)]);
        let names: Vec<&str> = merged.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["Mine", "Mine (2)"]);
        assert_eq!(summary.presets_added, 1);
        assert_eq!(summary.presets_skipped, 0);
    }

    #[test]
    fn identical_settings_are_not_copied_even_under_another_name() {
        let saved = vec![preset("Mine", UserTheme::default())];
        let (merged, summary) = merge_presets(&saved, &[preset("Other", UserTheme::default())]);
        assert_eq!(merged.len(), 1);
        assert_eq!(summary.presets_added, 0);
        assert_eq!(summary.presets_skipped, 1);
    }

    #[test]
    fn keep_only_drops_unselected_parts() {
        let mut bundle = ThemeBundle {
            display: Some(sample_display()),
            user_theme: Some(UserTheme::default()),
            presets: vec![preset("Mine", UserTheme::default())],
        };
        bundle.keep_only(Selection {
            appearance: false,
            presets: true,
        });
        assert_eq!(bundle.display, None);
        assert_eq!(bundle.user_theme, None);
        assert_eq!(bundle.presets.len(), 1);
    }

    #[test]
    fn identical_incoming_presets_are_copied_once() {
        let incoming = vec![
            preset("A", UserTheme::default()),
            preset("B", UserTheme::default()),
        ];
        let (merged, summary) = merge_presets(&[], &incoming);
        assert_eq!(merged.len(), 1);
        assert_eq!(summary.presets_added, 1);
        assert_eq!(summary.presets_skipped, 1);
    }

    #[test]
    fn exports_toml_and_imports_legacy_theme_txt() {
        let bundle = ThemeBundle {
            display: Some(sample_display()),
            user_theme: Some(UserTheme::default()),
            presets: vec![preset("Legacy", UserTheme::default())],
        };
        let toml_text = export_text(&bundle);
        assert!(toml::from_str::<toml::Table>(&toml_text).is_ok());
        assert_eq!(parse(&toml_text).unwrap(), bundle);

        let legacy = "format_version = 1\n\n[display]\ntheme = sakura\nwindow_fade = off\n\n[user_theme]\nbg = 112233\n\n[preset:OldPreset]\nbg = 445566\n";
        let parsed = parse(legacy).unwrap();
        assert_eq!(parsed.display.unwrap().theme, crate::Theme::Sakura);
        assert_eq!(parsed.user_theme.unwrap().bg, [0x11, 0x22, 0x33]);
        assert_eq!(parsed.presets.len(), 1);
        assert_eq!(parsed.presets[0].name, "OldPreset");
        assert_eq!(parsed.presets[0].theme.bg, [0x44, 0x55, 0x66]);
    }
}
