use once_cell::sync::Lazy;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use syntect::easy::HighlightLines;
use syntect::highlighting::{Style as SynStyle, ThemeSet};
use syntect::parsing::SyntaxSet;

/// Global syntax definitions (loaded once, shared across all highlighting calls)
static SYNTAX_SET: Lazy<SyntaxSet> = Lazy::new(SyntaxSet::load_defaults_newlines);

/// Global theme definitions (loaded once, shared across all highlighting calls)
static THEME_SET: Lazy<ThemeSet> = Lazy::new(ThemeSet::load_defaults);

#[cfg(test)]
mod tests {
    use super::*;

    /// 所有已加载语法自动可达，新增语法无需再维护业务侧语言白名单。
    #[test]
    fn every_registered_extension_round_trips_to_its_syntax() {
        let mut checked = 0;
        for syntax in SYNTAX_SET.syntaxes() {
            for extension in &syntax.file_extensions {
                if extension.is_empty() {
                    continue;
                }
                let expected = SYNTAX_SET.find_syntax_by_extension(extension).unwrap();
                for path in [
                    format!("dir/{extension}"),
                    format!("dir/source.{extension}"),
                    format!("C:\\dir\\source.{}", extension.to_ascii_uppercase()),
                ] {
                    let language = language_for_path(&path);
                    assert_eq!(language, expected.name, "{path}");
                    assert_eq!(find_syntax(language).scope, expected.scope, "{path}");
                    checked += 1;
                }
            }
        }
        assert!(checked > 0, "必须实际遍历语法库，不能空转");
    }

    #[test]
    fn special_filenames_and_previously_unlisted_languages_are_detected() {
        for path in ["Makefile", "lib.c", "Main.java", "query.sql", "a.yaml"] {
            let language = language_for_path(path);
            assert_ne!(language, "Plain Text", "{path}");
            assert_eq!(find_syntax(language).name, language);
        }
    }

    #[test]
    fn unknown_files_preserve_plain_text_without_reading_the_filesystem() {
        for path in [
            "",
            "README",
            "notes.txt",
            "unknown.starcode_unknown_ext",
            "dir.rs/README",
            "dir.py\\README",
        ] {
            assert_eq!(language_for_path(path), "Plain Text", "{path}");
            let text = "中文 λ <tag> + arbitrary text";
            assert_eq!(
                highlight_line(text, language_for_path(path)).to_string(),
                text
            );
        }
    }

    #[test]
    fn language_tokens_follow_the_library_without_cross_language_aliases() {
        for token in [
            "bash",
            "shell",
            "zsh",
            "sass",
            "docker",
            "make",
            "typescript",
            "tsx",
            "jsx",
        ] {
            let expected = SYNTAX_SET
                .find_syntax_by_name(token)
                .or_else(|| SYNTAX_SET.find_syntax_by_token(token))
                .unwrap_or_else(|| SYNTAX_SET.find_syntax_plain_text());
            assert_eq!(find_syntax(token).scope, expected.scope, "{token}");
        }
    }
}

/// Convert syntect color to ratatui color
fn to_ratatui_color(c: syntect::highlighting::Color) -> Color {
    Color::Rgb(c.r, c.g, c.b)
}

/// Convert syntect style to ratatui style
fn to_ratatui_style(s: SynStyle) -> Style {
    let mut style = Style::default().fg(to_ratatui_color(s.foreground));
    let font = s.font_style;
    if font.contains(syntect::highlighting::FontStyle::BOLD) {
        style = style.add_modifier(Modifier::BOLD);
    }
    if font.contains(syntect::highlighting::FontStyle::ITALIC) {
        style = style.add_modifier(Modifier::ITALIC);
    }
    if font.contains(syntect::highlighting::FontStyle::UNDERLINE) {
        style = style.add_modifier(Modifier::UNDERLINED);
    }
    style
}

/// 直接查询语法库的名称与扩展名，不维护独立的语言白名单或别名表。
fn find_syntax(language: &str) -> &'static syntect::parsing::SyntaxReference {
    SYNTAX_SET
        .find_syntax_by_name(language)
        .or_else(|| SYNTAX_SET.find_syntax_by_token(language))
        .unwrap_or_else(|| SYNTAX_SET.find_syntax_plain_text())
}

/// 根据语法库识别完整文件名和扩展名；不读磁盘，未知文件统一回退为纯文本。
/// 同时接受两种路径分隔符，父目录中的点不参与扩展名识别。
pub fn language_for_path(path: &str) -> &'static str {
    let filename = path.rsplit(['/', '\\']).next().unwrap_or("");
    let syntax = SYNTAX_SET
        .find_syntax_by_extension(filename)
        .or_else(|| {
            filename
                .match_indices('.')
                .find_map(|(index, _)| SYNTAX_SET.find_syntax_by_extension(&filename[index + 1..]))
        })
        .unwrap_or_else(|| SYNTAX_SET.find_syntax_plain_text());
    syntax.name.as_str()
}

/// Highlight a single diff line with standard diff coloring:
/// - Lines starting with `+` (not `+++`): green
/// - Lines starting with `-` (not `---`): red
/// - Lines starting with `@@`: cyan
/// - File headers (`+++`, `---`): bold cyan
/// - Context: dark gray
fn highlight_diff_line(line: &str) -> Line<'static> {
    let style = if line.starts_with('+') && !line.starts_with("+++") {
        Style::default().fg(Color::Green)
    } else if line.starts_with('-') && !line.starts_with("---") {
        Style::default().fg(Color::Red)
    } else if line.starts_with("@@") {
        Style::default().fg(Color::Cyan)
    } else if line.starts_with("+++") || line.starts_with("---") {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    Line::from(Span::styled(line.to_string(), style))
}

/// Highlight a single line of code using syntect's TextMate grammar engine.
///
/// For diff/patch languages, uses custom diff coloring instead.
/// For unknown languages, falls back to plain text.
///
/// Note: This creates a new `HighlightLines` per call. For batch highlighting
/// of multi-line code blocks, use `highlight_code_block` instead.
pub fn highlight_line(line: &str, language: &str) -> Line<'static> {
    if language == "diff" || language == "patch" {
        return highlight_diff_line(line);
    }

    let syntax = find_syntax(language);
    let theme = &THEME_SET.themes["base16-ocean.dark"];
    let mut highlighter = HighlightLines::new(syntax, theme);

    let ranges = highlighter
        .highlight_line(line, &SYNTAX_SET)
        .unwrap_or_default();
    let spans: Vec<Span<'static>> = ranges
        .into_iter()
        .map(|(style, text)| Span::styled(text.to_string(), to_ratatui_style(style)))
        .collect();

    if spans.is_empty() {
        Line::from(Span::raw(line.to_string()))
    } else {
        Line::from(spans)
    }
}

/// Highlight a full code block (multiple lines) using a single `HighlightLines` instance.
///
/// This is more efficient than calling `highlight_line` per line because:
/// 1. Single `HighlightLines` instance (avoids repeated initialization)
/// 2. Maintains state across lines (e.g. multi-line comments)
///
/// Returns a Vec of ratatui `Line`s with syntax highlighting.
pub fn highlight_block(code: &str, language: &str) -> Vec<Line<'static>> {
    if language == "diff" || language == "patch" {
        return code.lines().map(highlight_diff_line).collect();
    }

    let syntax = find_syntax(language);
    let theme = &THEME_SET.themes["base16-ocean.dark"];
    let mut highlighter = HighlightLines::new(syntax, theme);

    code.lines()
        .map(|line| {
            let ranges = highlighter
                .highlight_line(line, &SYNTAX_SET)
                .unwrap_or_default();
            let spans: Vec<Span<'static>> = ranges
                .into_iter()
                .map(|(style, text)| Span::styled(text.to_string(), to_ratatui_style(style)))
                .collect();

            if spans.is_empty() {
                Line::from(Span::raw(line.to_string()))
            } else {
                Line::from(spans)
            }
        })
        .collect()
}
