use crate::ui::themes::{Theme, ThemeManager};
use once_cell::sync::Lazy;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use syntect::easy::HighlightLines;
use syntect::highlighting::{
    Color as SynColor, FontStyle, Style as SynStyle, StyleModifier, Theme as SynTheme, ThemeItem,
};
use syntect::parsing::SyntaxSet;

/// Global syntax definitions (loaded once, shared across all highlighting calls)
static SYNTAX_SET: Lazy<SyntaxSet> = Lazy::new(SyntaxSet::load_defaults_newlines);

/// 只让 syntect 识别语义类别，不引入独立的明暗色板。
/// 标记色不会绘制；转换时读取当前 Theme，保留 Indexed / Reset 等原始颜色类型。
static SEMANTIC_THEME: Lazy<SynTheme> = Lazy::new(|| {
    let mut theme = SynTheme::default();
    theme.settings.foreground = Some(semantic_marker(0));
    for (scope, role, font_style) in [
        (
            "keyword, storage, constant, support.type, entity.name.type",
            1,
            FontStyle::empty(),
        ),
        ("string", 2, FontStyle::empty()),
        ("comment", 3, FontStyle::ITALIC),
        (
            "entity.name.function, support.function, entity.name.tag",
            4,
            FontStyle::empty(),
        ),
    ] {
        theme.scopes.push(ThemeItem {
            scope: scope.parse().expect("内置语义 scope 必须有效"),
            style: StyleModifier {
                foreground: Some(semantic_marker(role)),
                font_style: Some(font_style),
                ..StyleModifier::default()
            },
        });
    }
    theme
});

fn semantic_marker(role: u8) -> SynColor {
    SynColor {
        r: role,
        g: 0,
        b: 0,
        a: 255,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Color;

    #[test]
    fn custom_palette_drives_syntect_tokens_and_plain_text() {
        let mut theme = Theme::default_light();
        theme.keyword = Color::Rgb(11, 22, 33);
        theme.string = Color::Indexed(121);
        theme.comment = Color::Rgb(44, 55, 66);
        theme.function = Color::Indexed(122);
        theme.code_fg = Color::Rgb(77, 88, 99);
        theme.code_bg = Color::Reset;
        ThemeManager::with_theme(&theme, || {
            let source = "fn greet() { let value = \"hello\"; } // note";
            let single = highlight_line(source, "rust");
            assert_eq!(single.to_string(), source);
            assert_eq!(highlight_block(source, "rust"), vec![single.clone()]);
            for (token, color) in [
                ("fn", theme.keyword),
                ("greet", theme.function),
                ("hello", theme.string),
                ("note", theme.comment),
            ] {
                assert!(
                    single
                        .spans
                        .iter()
                        .any(|span| span.content.contains(token) && span.style.fg == Some(color)),
                    "{token} 必须读取自定义主题: {single:?}"
                );
            }
            assert!(single
                .spans
                .iter()
                .all(|span| span.style.bg == Some(theme.code_bg)));
            assert!(single.spans.iter().all(|span| [
                theme.keyword,
                theme.string,
                theme.comment,
                theme.function,
                theme.code_fg
            ]
            .contains(&span.style.fg.unwrap())));
            let plain = highlight_line("plain text", "unknown-language");
            assert!(plain
                .spans
                .iter()
                .all(|span| span.style.fg == Some(theme.code_fg)));
            for line in [
                highlight_line("\x1b[31mexternal\x1b[0m", "rust"),
                highlight_block("\x1b[31mexternal\x1b[0m", "rust").remove(0),
            ] {
                assert_eq!(line.to_string(), "external");
                assert_eq!(line.spans[0].style.fg, Some(Color::Red));
            }
        });
    }

    #[test]
    fn custom_palette_drives_diff_and_multiline_comment() {
        let mut theme = Theme::default_light();
        theme.diff_added = Color::Indexed(130);
        theme.diff_removed = Color::Indexed(131);
        theme.info = Color::Rgb(23, 45, 67);
        theme.subtle = Color::Indexed(132);
        theme.comment = Color::Indexed(133);
        ThemeManager::with_theme(&theme, || {
            for (text, color) in [
                ("+added", theme.diff_added),
                ("-removed", theme.diff_removed),
                ("@@ hunk", theme.info),
                ("+++ file", theme.info),
                (" context", theme.subtle),
            ] {
                assert_eq!(highlight_line(text, "diff").spans[0].style.fg, Some(color));
                assert_eq!(
                    highlight_block(text, "patch")[0].spans[0].style.fg,
                    Some(color)
                );
            }
            let block = highlight_block("/* first\nsecond */", "rust");
            assert!(block[1].spans.iter().any(
                |span| span.content.contains("second") && span.style.fg == Some(theme.comment)
            ));
        });
    }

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

/// 把语法类别映射回主题语义色，不转换自定义主题的颜色类型。
fn to_ratatui_style(s: SynStyle, theme: &Theme) -> Style {
    let foreground = match s.foreground.r {
        1 => theme.keyword,
        2 => theme.string,
        3 => theme.comment,
        4 => theme.function,
        _ => theme.code_fg,
    };
    let mut style = Style::default().fg(foreground).bg(theme.code_bg);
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

/// diff 的增删、头部与上下文分别读取当前主题的语义色。
fn highlight_diff_line(line: &str, theme: &Theme) -> Line<'static> {
    let style = if line.starts_with('+') && !line.starts_with("+++") {
        Style::default().fg(theme.diff_added)
    } else if line.starts_with('-') && !line.starts_with("---") {
        Style::default().fg(theme.diff_removed)
    } else if line.starts_with("@@") {
        Style::default().fg(theme.info)
    } else if line.starts_with("+++") || line.starts_with("---") {
        Style::default().fg(theme.info).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme.subtle)
    };
    let spans = crate::ui::utils::render::parse_ansi_text(line)
        .into_iter()
        .map(|mut span| {
            span.style = style.patch(span.style);
            span
        })
        .collect::<Vec<_>>();
    Line::from(spans)
}

enum LineHighlighterMode {
    Diff,
    Syntax(HighlightLines<'static>),
}

/// 跨多行复用的高亮器：只构造一次 `HighlightLines`，顺序喂行。
///
/// 之前逐行调用 [`highlight_line`] 会为每一行重新构造 `HighlightLines`
/// （语法查找 + 解析状态初始化），2000 行工具输出就是 2000 次初始化，
/// 而且多行注释/字符串的跨行状态也丢了。
pub struct LineHighlighter {
    theme: Theme,
    mode: LineHighlighterMode,
}

impl LineHighlighter {
    pub fn new(language: &str) -> Self {
        let theme = (*ThemeManager::current_theme()).clone();
        let mode = if language == "diff" || language == "patch" {
            LineHighlighterMode::Diff
        } else {
            LineHighlighterMode::Syntax(HighlightLines::new(find_syntax(language), &SEMANTIC_THEME))
        };
        Self { theme, mode }
    }

    /// 高亮一行。diff/patch 用自定义 diff 配色；带 ANSI 的行保留原色。
    pub fn highlight_line(&mut self, line: &str) -> Line<'static> {
        let theme = &self.theme;
        if matches!(self.mode, LineHighlighterMode::Diff) {
            return highlight_diff_line(line, theme);
        }
        // 外部 ANSI 保留其原色，转成样式而不是作为源码文字显示。
        if line.contains('\x1b') {
            return Line::from(crate::ui::utils::render::parse_ansi_text(line));
        }

        let ranges = match &mut self.mode {
            LineHighlighterMode::Syntax(highlighter) => highlighter
                .highlight_line(line, &SYNTAX_SET)
                .unwrap_or_default(),
            LineHighlighterMode::Diff => unreachable!(),
        };
        let spans: Vec<Span<'static>> = ranges
            .into_iter()
            .map(|(style, text)| Span::styled(text.to_string(), to_ratatui_style(style, theme)))
            .collect();

        if spans.is_empty() {
            Line::from(Span::styled(
                line.to_string(),
                Style::default().fg(theme.code_fg).bg(theme.code_bg),
            ))
        } else {
            Line::from(spans)
        }
    }
}

/// Highlight a single line of code using syntect's TextMate grammar engine.
///
/// For diff/patch languages, uses custom diff coloring instead.
/// For unknown languages, falls back to plain text.
///
/// Note: This creates a new `HighlightLines` per call. For batch highlighting
/// of multi-line code blocks, use [`LineHighlighter`] (or `highlight_block`)
/// instead so one parser state is reused across lines.
pub fn highlight_line(line: &str, language: &str) -> Line<'static> {
    LineHighlighter::new(language).highlight_line(line)
}

/// Highlight a full code block (multiple lines) using a single `HighlightLines` instance.
///
/// This is more efficient than calling `highlight_line` per line because:
/// 1. Single `HighlightLines` instance (avoids repeated initialization)
/// 2. Maintains state across lines (e.g. multi-line comments)
///
/// Returns a Vec of ratatui `Line`s with syntax highlighting.
pub fn highlight_block(code: &str, language: &str) -> Vec<Line<'static>> {
    let theme = ThemeManager::current_theme();
    if language == "diff" || language == "patch" {
        return code
            .lines()
            .map(|line| highlight_diff_line(line, &theme))
            .collect();
    }

    let syntax = find_syntax(language);
    let mut highlighter = HighlightLines::new(syntax, &SEMANTIC_THEME);

    code.lines()
        .map(|line| {
            if line.contains('\x1b') {
                return Line::from(crate::ui::utils::render::parse_ansi_text(line));
            }
            let ranges = highlighter
                .highlight_line(line, &SYNTAX_SET)
                .unwrap_or_default();
            let spans: Vec<Span<'static>> = ranges
                .into_iter()
                .map(|(style, text)| {
                    Span::styled(text.to_string(), to_ratatui_style(style, &theme))
                })
                .collect();

            if spans.is_empty() {
                Line::from(Span::styled(
                    line.to_string(),
                    Style::default().fg(theme.code_fg).bg(theme.code_bg),
                ))
            } else {
                Line::from(spans)
            }
        })
        .collect()
}
