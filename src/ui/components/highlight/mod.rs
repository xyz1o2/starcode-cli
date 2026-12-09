/// Syntax highlighting and UI enhancement modules.
///
/// Provides:
/// - Syntax highlighting for code blocks
/// - Structured diff rendering
/// - Global search dialog
/// - Context visualization
/// - Session management
/// - History search
/// - Quick open
/// - Compression visualization
/// - Theme picker
/// - Usage statistics
/// - Export functionality
use crate::ui::themes::ThemeManager;
use ratatui::style::Color;
use std::collections::HashMap;
use std::sync::OnceLock;

pub mod compression;
pub mod context_viz;
pub mod diff;
pub mod export;
pub mod fuzzy_picker;
pub mod history;
pub mod quick_open;
pub mod search;
pub mod session;
pub mod stats;
pub mod theme_picker;

/// 应用生成 ANSI 时复用主题色；外部输出的 ANSI 不经过此映射。
mod colors {
    use ratatui::style::Color;

    pub const RESET: &str = "\x1b[0m";

    pub fn foreground(color: Color) -> String {
        sgr_color(color, false)
    }

    pub fn background(color: Color) -> String {
        sgr_color(color, true)
    }

    fn sgr_color(color: Color, background: bool) -> String {
        let extended = if background { 48 } else { 38 };
        let index = match color {
            Color::Reset => return format!("\x1b[{}m", if background { 49 } else { 39 }),
            Color::Rgb(r, g, b) => return format!("\x1b[{extended};2;{r};{g};{b}m"),
            Color::Indexed(index) => return format!("\x1b[{extended};5;{index}m"),
            Color::Black => 0,
            Color::Red => 1,
            Color::Green => 2,
            Color::Yellow => 3,
            Color::Blue => 4,
            Color::Magenta => 5,
            Color::Cyan => 6,
            Color::Gray => 7,
            Color::DarkGray => 8,
            Color::LightRed => 9,
            Color::LightGreen => 10,
            Color::LightYellow => 11,
            Color::LightBlue => 12,
            Color::LightMagenta => 13,
            Color::LightCyan => 14,
            Color::White => 15,
        };
        let base = if background { 40 } else { 30 };
        let code = if index < 8 {
            base + index
        } else {
            base + 60 + index - 8
        };
        format!("\x1b[{code}m")
    }
}

/// Token type for syntax highlighting
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TokenKind {
    Keyword,
    String,
    Number,
    Comment,
    Function,
    Type,
    Variable,
    Operator,
    Punctuation,
    Constant,
    Property,
    Tag,
    Attribute,
    Plain,
}

impl TokenKind {
    pub fn ansi_code(&self) -> String {
        colors::foreground(self.color())
    }

    fn color(&self) -> Color {
        let theme = ThemeManager::current_theme();
        match self {
            TokenKind::Keyword | TokenKind::Number | TokenKind::Constant => theme.keyword,
            TokenKind::String => theme.string,
            TokenKind::Comment | TokenKind::Punctuation => theme.comment,
            TokenKind::Function | TokenKind::Property | TokenKind::Tag => theme.function,
            TokenKind::Type | TokenKind::Attribute => theme.secondary,
            TokenKind::Variable | TokenKind::Operator | TokenKind::Plain => theme.code_fg,
        }
    }
}

/// Simple regex-based syntax highlighter (fast, no tree-sitter dependency)
pub struct SyntaxHighlighter {
    /// Language-specific keyword sets
    keywords: HashMap<&'static str, Vec<&'static str>>,
}

impl Default for SyntaxHighlighter {
    fn default() -> Self {
        Self::new()
    }
}

impl SyntaxHighlighter {
    pub fn new() -> Self {
        let mut keywords: HashMap<&'static str, Vec<&'static str>> = HashMap::new();

        // Rust keywords
        keywords.insert(
            "rust",
            vec![
                "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else",
                "enum", "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match",
                "mod", "move", "mut", "pub", "ref", "return", "self", "Self", "static", "struct",
                "super", "trait", "true", "type", "unsafe", "use", "where", "while", "yield",
            ],
        );

        // Python keywords
        keywords.insert(
            "python",
            vec![
                "and", "as", "assert", "async", "await", "break", "class", "continue", "def",
                "del", "elif", "else", "except", "False", "finally", "for", "from", "global", "if",
                "import", "in", "is", "lambda", "None", "nonlocal", "not", "or", "pass", "raise",
                "return", "True", "try", "while", "with", "yield",
            ],
        );

        // JavaScript/TypeScript keywords
        keywords.insert(
            "javascript",
            vec![
                "async",
                "await",
                "break",
                "case",
                "catch",
                "class",
                "const",
                "continue",
                "debugger",
                "default",
                "delete",
                "do",
                "else",
                "enum",
                "export",
                "extends",
                "false",
                "finally",
                "for",
                "function",
                "if",
                "import",
                "in",
                "instanceof",
                "let",
                "new",
                "null",
                "of",
                "return",
                "super",
                "switch",
                "this",
                "throw",
                "true",
                "try",
                "typeof",
                "undefined",
                "var",
                "void",
                "while",
                "with",
                "yield",
            ],
        );
        keywords.insert("typescript", keywords.get("javascript").unwrap().clone());

        // Go keywords
        keywords.insert(
            "go",
            vec![
                "break",
                "case",
                "chan",
                "const",
                "continue",
                "default",
                "defer",
                "else",
                "fallthrough",
                "for",
                "func",
                "go",
                "goto",
                "if",
                "import",
                "interface",
                "map",
                "package",
                "range",
                "return",
                "select",
                "struct",
                "switch",
                "type",
                "var",
            ],
        );

        // Java keywords
        keywords.insert(
            "java",
            vec![
                "abstract",
                "assert",
                "boolean",
                "break",
                "byte",
                "case",
                "catch",
                "char",
                "class",
                "const",
                "continue",
                "default",
                "do",
                "double",
                "else",
                "enum",
                "extends",
                "final",
                "finally",
                "float",
                "for",
                "goto",
                "if",
                "implements",
                "import",
                "instanceof",
                "int",
                "interface",
                "long",
                "native",
                "new",
                "package",
                "private",
                "protected",
                "public",
                "return",
                "short",
                "static",
                "strictfp",
                "super",
                "switch",
                "synchronized",
                "this",
                "throw",
                "throws",
                "transient",
                "try",
                "void",
                "volatile",
                "while",
            ],
        );

        // C/C++ keywords
        keywords.insert(
            "c",
            vec![
                "auto", "break", "case", "char", "const", "continue", "default", "do", "double",
                "else", "enum", "extern", "float", "for", "goto", "if", "inline", "int", "long",
                "register", "restrict", "return", "short", "signed", "sizeof", "static", "struct",
                "switch", "typedef", "union", "unsigned", "void", "volatile", "while",
            ],
        );
        keywords.insert("cpp", {
            let mut kw = keywords.get("c").unwrap().clone();
            kw.extend(vec![
                "alignas",
                "alignof",
                "and",
                "and_eq",
                "asm",
                "bitand",
                "bitor",
                "bool",
                "catch",
                "class",
                "compl",
                "concept",
                "const_cast",
                "consteval",
                "constexpr",
                "constinit",
                "co_await",
                "co_return",
                "co_yield",
                "decltype",
                "delete",
                "dynamic_cast",
                "explicit",
                "export",
                "false",
                "friend",
                "mutable",
                "namespace",
                "new",
                "noexcept",
                "not",
                "not_eq",
                "nullptr",
                "operator",
                "or",
                "or_eq",
            ]);
            kw
        });

        Self { keywords }
    }

    /// Detect language from file extension
    pub fn detect_language(&self, filename: &str) -> &'static str {
        let ext = filename.rsplit('.').next().unwrap_or("");
        match ext {
            "rs" => "rust",
            "py" | "pyw" => "python",
            "js" | "jsx" | "mjs" | "cjs" => "javascript",
            "ts" | "tsx" | "mts" | "cts" => "typescript",
            "go" => "go",
            "java" => "java",
            "c" | "h" => "c",
            "cpp" | "cc" | "cxx" | "hpp" | "hxx" => "cpp",
            "rb" => "ruby",
            "php" => "php",
            "swift" => "swift",
            "kt" | "kts" => "kotlin",
            "scala" => "scala",
            "sh" | "bash" | "zsh" => "shell",
            "sql" => "sql",
            "html" | "htm" => "html",
            "css" => "css",
            "json" => "json",
            "yaml" | "yml" => "yaml",
            "toml" => "toml",
            "xml" => "xml",
            "md" | "markdown" => "markdown",
            _ => "unknown",
        }
    }

    /// Highlight a single line of code
    pub fn highlight_line(&self, line: &str, language: &str) -> String {
        // 外部 ANSI 原样保留，避免把转义参数再次当作源码 token 着色。
        if language == "unknown" || language == "markdown" || line.contains('\x1b') {
            return line.to_string();
        }

        let theme = ThemeManager::current_theme();
        let base = format!(
            "{}{}",
            colors::foreground(theme.code_fg),
            colors::background(theme.code_bg)
        );
        let reset = format!("{}{base}", colors::RESET);
        let mut result = String::with_capacity(line.len() * 2);
        result.push_str(&base);
        let mut chars = line.char_indices().peekable();
        let keywords = self.keywords.get(language);

        while let Some((i, ch)) = chars.next() {
            match ch {
                // Comments
                '/' if line
                    .get(i + 1..)
                    .map(|s| s.starts_with('/'))
                    .unwrap_or(false) =>
                {
                    result.push_str(&TokenKind::Comment.ansi_code());
                    result.push_str(&line[i..]);
                    result.push_str(colors::RESET);
                    return result;
                }
                '#' if language == "python" || language == "ruby" || language == "shell" => {
                    result.push_str(&TokenKind::Comment.ansi_code());
                    result.push_str(&line[i..]);
                    result.push_str(colors::RESET);
                    return result;
                }
                // Strings
                '"' | '\'' | '`' => {
                    let quote = ch;
                    result.push_str(&TokenKind::String.ansi_code());
                    result.push(ch);
                    while let Some((_, c)) = chars.next() {
                        result.push(c);
                        if c == '\\' {
                            if let Some((_, escaped)) = chars.next() {
                                result.push(escaped);
                            }
                        } else if c == quote {
                            break;
                        }
                    }
                    result.push_str(&reset);
                }
                // Numbers
                '0'..='9' => {
                    result.push_str(&TokenKind::Number.ansi_code());
                    result.push(ch);
                    while let Some(&(_, next)) = chars.peek() {
                        if next.is_ascii_digit()
                            || next == '.'
                            || next == '_'
                            || next == 'x'
                            || next == 'b'
                        {
                            result.push(next);
                            chars.next();
                        } else {
                            break;
                        }
                    }
                    result.push_str(&reset);
                }
                // Identifiers and keywords
                'a'..='z' | 'A'..='Z' | '_' => {
                    let start = i;
                    let mut end = i + ch.len_utf8();
                    while let Some(&(_, next)) = chars.peek() {
                        if next.is_alphanumeric() || next == '_' {
                            end += next.len_utf8();
                            chars.next();
                        } else {
                            break;
                        }
                    }
                    let word = &line[start..end];
                    let kind = if keywords.map(|kw| kw.contains(&word)).unwrap_or(false) {
                        TokenKind::Keyword
                    } else if word
                        .chars()
                        .next()
                        .map(|c| c.is_uppercase())
                        .unwrap_or(false)
                    {
                        TokenKind::Type
                    } else {
                        TokenKind::Plain
                    };
                    result.push_str(&kind.ansi_code());
                    result.push_str(word);
                    result.push_str(&reset);
                }
                // Operators
                '+' | '-' | '*' | '/' | '=' | '!' | '<' | '>' | '&' | '|' | '^' | '%' | '~' => {
                    result.push_str(&TokenKind::Operator.ansi_code());
                    result.push(ch);
                    result.push_str(&reset);
                }
                // Punctuation
                '(' | ')' | '[' | ']' | '{' | '}' | ';' | ':' | ',' | '.' => {
                    result.push_str(&TokenKind::Punctuation.ansi_code());
                    result.push(ch);
                    result.push_str(&reset);
                }
                // Default
                _ => {
                    result.push(ch);
                }
            }
        }

        result.push_str(colors::RESET);
        result
    }

    /// Highlight an entire code block
    pub fn highlight_block(&self, code: &str, language: &str) -> String {
        code.lines()
            .map(|line| self.highlight_line(line, language))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Global syntax highlighter instance
static HIGHLIGHTER: OnceLock<SyntaxHighlighter> = OnceLock::new();

pub fn get_highlighter() -> &'static SyntaxHighlighter {
    HIGHLIGHTER.get_or_init(SyntaxHighlighter::new)
}

/// Highlight code with syntax highlighting
pub fn highlight_code(code: &str, language: &str) -> String {
    get_highlighter().highlight_block(code, language)
}

/// Detect language from filename
pub fn detect_language(filename: &str) -> &'static str {
    get_highlighter().detect_language(filename)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::themes::Theme;
    use crate::ui::utils::render::parse_ansi_text;

    #[test]
    fn generated_ansi_uses_custom_palette_and_restores_code_colors() {
        let mut theme = Theme::default_light();
        theme.keyword = Color::Rgb(12, 34, 56);
        theme.string = Color::Indexed(145);
        theme.comment = Color::Rgb(34, 56, 78);
        theme.function = Color::Indexed(146);
        theme.secondary = Color::Rgb(56, 78, 90);
        theme.code_fg = Color::Indexed(147);
        theme.code_bg = Color::Reset;
        ThemeManager::with_theme(&theme, || {
            for (kind, color) in [
                (TokenKind::Keyword, theme.keyword),
                (TokenKind::Number, theme.keyword),
                (TokenKind::Constant, theme.keyword),
                (TokenKind::String, theme.string),
                (TokenKind::Comment, theme.comment),
                (TokenKind::Punctuation, theme.comment),
                (TokenKind::Function, theme.function),
                (TokenKind::Property, theme.function),
                (TokenKind::Tag, theme.function),
                (TokenKind::Type, theme.secondary),
                (TokenKind::Attribute, theme.secondary),
                (TokenKind::Variable, theme.code_fg),
                (TokenKind::Operator, theme.code_fg),
                (TokenKind::Plain, theme.code_fg),
            ] {
                let spans = parse_ansi_text(&format!("{}token", kind.ansi_code()));
                assert_eq!(spans[0].style.fg, Some(color), "{kind:?}");
            }
            let code = "let Value = \"text\"; // note";
            let ansi = get_highlighter().highlight_line(code, "rust");
            let spans = parse_ansi_text(&ansi);
            assert_eq!(
                spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>(),
                code
            );
            assert!(spans
                .iter()
                .all(|span| span.style.bg == Some(theme.code_bg)));
            for (token, color) in [
                ("let", theme.keyword),
                ("Value", theme.secondary),
                ("text", theme.string),
                ("note", theme.comment),
            ] {
                assert!(spans
                    .iter()
                    .any(|span| span.content.contains(token) && span.style.fg == Some(color)));
            }
        });
    }

    #[test]
    fn external_ansi_remains_unchanged() {
        let mut theme = Theme::default_light();
        theme.keyword = Color::Rgb(17, 19, 23);
        ThemeManager::with_theme(&theme, || {
            let external = "\x1b[31mlet external = 1;\x1b[0m";
            assert_eq!(get_highlighter().highlight_line(external, "rust"), external);
        });
    }
}
