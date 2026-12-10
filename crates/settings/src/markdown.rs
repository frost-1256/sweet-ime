//! A small Markdown renderer for release notes: headings, bullet and
//! numbered lists, paragraphs, `**bold**`, `` `code` ``, `[links](url)` and
//! bare URLs. GitHub's generated pull request and compare links are shown
//! short (`#123`, `v1.0.0...v1.1.0`).

use sweet_ui::eframe::egui::{self, RichText};

#[derive(Clone, Debug, PartialEq)]
pub struct Span {
    pub text: String,
    pub bold: bool,
    pub code: bool,
    pub url: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Block {
    Heading(Vec<Span>),
    /// A list item: nesting depth, marker ("•" or "1."), contents.
    Item(usize, String, Vec<Span>),
    Paragraph(Vec<Span>),
    /// A blank line between blocks.
    Gap,
}

pub fn parse(text: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        let spaces = line[..line.len() - trimmed.len()]
            .chars()
            .filter(|c| *c == ' ' || *c == '\t')
            .count();
        let depth = (spaces / 2).min(6);
        let trimmed = trimmed.trim_end();
        if trimmed.is_empty() {
            if !matches!(blocks.last(), None | Some(Block::Gap)) {
                blocks.push(Block::Gap);
            }
            continue;
        }
        if let Some(rest) = heading(trimmed) {
            blocks.push(Block::Heading(inline(rest)));
        } else if let Some(rest) = ["- ", "* ", "+ "]
            .iter()
            .find_map(|marker| trimmed.strip_prefix(marker))
        {
            blocks.push(Block::Item(depth, "•".into(), inline(rest)));
        } else if let Some((number, rest)) = numbered(trimmed) {
            blocks.push(Block::Item(depth, format!("{number}."), inline(rest)));
        } else if trimmed.chars().all(|c| matches!(c, '-' | '*' | '_')) && trimmed.len() >= 3 {
            // A horizontal rule.
            if !matches!(blocks.last(), None | Some(Block::Gap)) {
                blocks.push(Block::Gap);
            }
        } else if let Some(Block::Paragraph(spans)) = blocks.last_mut() {
            // A soft line break continues the paragraph.
            spans.push(plain(" "));
            spans.extend(inline(trimmed));
        } else {
            blocks.push(Block::Paragraph(inline(trimmed)));
        }
    }
    while matches!(blocks.last(), Some(Block::Gap)) {
        blocks.pop();
    }
    blocks
}

fn heading(line: &str) -> Option<&str> {
    let hashes = line.chars().take_while(|&c| c == '#').count();
    if (1..=6).contains(&hashes) {
        line[hashes..].strip_prefix(' ').map(str::trim)
    } else {
        None
    }
}

fn numbered(line: &str) -> Option<(&str, &str)> {
    let digits = line.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let rest = line[digits..]
        .strip_prefix(". ")
        .or_else(|| line[digits..].strip_prefix(") "))?;
    Some((&line[..digits], rest))
}

fn plain(text: &str) -> Span {
    Span {
        text: text.into(),
        bold: false,
        code: false,
        url: None,
    }
}

/// Splits a line into styled spans.
pub fn inline(line: &str) -> Vec<Span> {
    let mut spans: Vec<Span> = Vec::new();
    let mut text = String::new();
    let mut bold = false;
    let flush = |text: &mut String, spans: &mut Vec<Span>, bold: bool| {
        if !text.is_empty() {
            spans.push(Span {
                bold,
                ..plain(&std::mem::take(text))
            });
        }
    };
    let mut rest = line;
    while let Some(c) = rest.chars().next() {
        if let Some(after) = rest.strip_prefix("**") {
            flush(&mut text, &mut spans, bold);
            bold = !bold;
            rest = after;
        } else if c == '`'
            && let Some(end) = rest[1..].find('`')
        {
            flush(&mut text, &mut spans, bold);
            spans.push(Span {
                code: true,
                ..plain(&rest[1..1 + end])
            });
            rest = &rest[end + 2..];
        } else if c == '['
            && let Some((label, url, after)) = link(rest)
        {
            flush(&mut text, &mut spans, bold);
            spans.push(Span {
                bold,
                url: Some(url.into()),
                ..plain(label)
            });
            rest = after;
        } else if rest.starts_with("https://") || rest.starts_with("http://") {
            flush(&mut text, &mut spans, bold);
            let end = rest
                .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"'))
                .unwrap_or(rest.len());
            // Leave closing punctuation to the sentence.
            let url = rest[..end].trim_end_matches(['.', ',', ')', '、', '。']);
            if safe_url(url) {
                spans.push(Span {
                    bold,
                    url: Some(url.into()),
                    ..plain(&short_url(url))
                });
                rest = &rest[url.len()..];
            } else {
                text.push(c);
                rest = &rest[c.len_utf8()..];
            }
        } else {
            text.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    flush(&mut text, &mut spans, bold);
    spans
}

fn safe_url(url: &str) -> bool {
    let Some(after_scheme) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return false;
    };
    if url.contains(char::is_whitespace) || url.chars().any(char::is_control) || url.contains('\\')
    {
        return false;
    }
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    !authority.is_empty()
}

/// `[label](url)` at the start of `s`: the label, the URL, and what follows.
fn link(s: &str) -> Option<(&str, &str, &str)> {
    let close = s.find("](")?;
    let label = &s[1..close];
    let after_label = &s[close + 2..];
    let end = after_label.find(')')?;
    let url = &after_label[..end];
    if label.contains('[') || !safe_url(url) {
        return None;
    }
    Some((label, url, &after_label[end + 1..]))
}

/// GitHub pull request, issue and compare links as GitHub shows them.
fn short_url(url: &str) -> String {
    let Some(path) = url.strip_prefix("https://github.com/") else {
        return url.into();
    };
    let parts: Vec<&str> = path.split('/').collect();
    match parts.as_slice() {
        [_, _, "pull" | "issues", number] if number.chars().all(|c| c.is_ascii_digit()) => {
            format!("#{number}")
        }
        [_, _, "compare", range] => (*range).into(),
        _ => url.into(),
    }
}

/// Draws `blocks` in the available width.
pub fn show(ui: &mut egui::Ui, blocks: &[Block]) {
    let body = ui.text_style_height(&egui::TextStyle::Body);
    ui.spacing_mut().item_spacing.y = 4.0;
    for block in blocks {
        match block {
            Block::Heading(spans) => {
                ui.add_space(4.0);
                line(ui, spans, |t| {
                    t.strong().size(body + 1.0).family(sweet_ui::bold_family())
                });
            }
            Block::Item(depth, marker, spans) => {
                ui.horizontal_top(|ui| {
                    ui.add_space(4.0 + *depth as f32 * 16.0);
                    let marker_w = if marker == "•" { 12.0 } else { 20.0 };
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(marker_w, body), egui::Sense::hover());
                    ui.painter().text(
                        rect.left_center(),
                        egui::Align2::LEFT_CENTER,
                        marker,
                        egui::TextStyle::Body.resolve(ui.style()),
                        ui.visuals().weak_text_color(),
                    );
                    ui.vertical(|ui| line(ui, spans, |t| t));
                });
            }
            Block::Paragraph(spans) => line(ui, spans, |t| t),
            Block::Gap => ui.add_space(6.0),
        }
    }
}

fn line(ui: &mut egui::Ui, spans: &[Span], style: impl Fn(RichText) -> RichText) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        for span in spans {
            let mut text = style(RichText::new(&span.text));
            if span.bold {
                text = text.strong().family(sweet_ui::bold_family());
            }
            if span.code {
                text = text.code();
            }
            match &span.url {
                Some(url) => {
                    let link = ui.hyperlink_to(text, url);
                    crate::appearance::tooltip(ui, link, url);
                }
                None => {
                    ui.label(text);
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(spans: &[Span]) -> Vec<(&str, bool, Option<&str>)> {
        spans
            .iter()
            .map(|s| (s.text.as_str(), s.bold, s.url.as_deref()))
            .collect()
    }

    #[test]
    fn parses_release_note_blocks() {
        let blocks = parse(
            "- **Linux**: 修正しました(#156)。\n\n## What's Changed\n* Fix it by @someone in https://github.com/o/r/pull/12\n\n\n**Full Changelog**: https://github.com/o/r/compare/v1.0.0...v1.1.0",
        );
        assert_eq!(blocks.len(), 6, "{blocks:?}");
        let Block::Item(0, marker, spans) = &blocks[0] else {
            panic!("{:?}", blocks[0]);
        };
        assert_eq!(marker, "•");
        assert_eq!(
            texts(spans),
            [
                ("Linux", true, None),
                (": 修正しました(#156)。", false, None)
            ]
        );
        assert_eq!(blocks[1], Block::Gap);
        assert!(matches!(&blocks[2], Block::Heading(s) if s[0].text == "What's Changed"));
        let Block::Item(_, _, spans) = &blocks[3] else {
            panic!("{:?}", blocks[3]);
        };
        assert_eq!(
            texts(spans).last(),
            Some(&("#12", false, Some("https://github.com/o/r/pull/12")))
        );
        let Block::Paragraph(spans) = &blocks[5] else {
            panic!("{:?}", blocks[5]);
        };
        assert_eq!(texts(spans)[0], ("Full Changelog", true, None));
        assert_eq!(spans.last().unwrap().text, "v1.0.0...v1.1.0");
    }

    #[test]
    fn parses_code_links_and_numbered_items() {
        let blocks =
            parse("1. Check `SHA256SUMS` and [the guide](https://example.com/a).\n  - nested");
        let Block::Item(0, marker, spans) = &blocks[0] else {
            panic!("{:?}", blocks[0]);
        };
        assert_eq!(marker, "1.");
        assert!(spans[1].code && spans[1].text == "SHA256SUMS");
        assert_eq!(spans[3].url.as_deref(), Some("https://example.com/a"));
        assert_eq!(spans[3].text, "the guide");
        assert_eq!(spans[4].text, ".");
        assert!(matches!(&blocks[1], Block::Item(1, m, _) if m == "•"));
    }

    #[test]
    fn unmatched_markup_stays_text() {
        let spans = inline("a ` b [c] (d) https://example.com/x).");
        let joined: String = spans.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(joined, "a ` b [c] (d) https://example.com/x).");
        assert_eq!(spans.last().unwrap().text, ").");
    }

    #[test]
    fn rejects_unsafe_link_schemes_and_clamps_depth() {
        for bad in [
            "[x](file:///etc/passwd)",
            "[x](javascript:alert(1))",
            r"[x](\\evil\share\a.exe)",
            "[x]()",
            "[x](https:///no-host)",
            "[x](https://example.com/a\x07b)",
        ] {
            let spans = inline(bad);
            assert!(
                spans.iter().all(|s| s.url.is_none()),
                "expected no link for {bad}, got {spans:?}"
            );
        }
        assert!(
            inline("[ok](https://example.com/path?a=1#h)")
                .iter()
                .any(|s| s.url.as_deref() == Some("https://example.com/path?a=1#h"))
        );

        let deep_spaces = " ".repeat(40) + "- nested";
        let deep_ideographic = "\u{3000}".repeat(20) + "- nested";
        assert!(matches!(
            parse(&deep_spaces).as_slice(),
            [Block::Item(6, _, _)]
        ));
        assert!(matches!(
            parse(&deep_ideographic).as_slice(),
            [Block::Item(0, _, _)]
        ));
    }
}
