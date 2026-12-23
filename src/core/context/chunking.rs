/// 优先使用 AST 边界；不支持的语法通过结构化文本边界无损分块。
pub struct SmartChunker;

#[derive(Debug, Clone, PartialEq)]
pub struct CodeChunk {
    pub content: String,
    /// 原文切片占用的行号，从 1 开始，包含首尾行。
    pub start_line: usize,
    pub end_line: usize,
    pub context_header: Option<String>,
}

impl CodeChunk {
    /// `content` 必须是非空且未经改写的原文切片。
    pub(super) fn from_text(content: &str, start_line: usize) -> Self {
        let newlines = content.bytes().filter(|&byte| byte == b'\n').count();
        Self {
            content: content.to_owned(),
            start_line,
            // 尾部换行属于其终止的行，而不是下一行。
            end_line: start_line + newlines - usize::from(content.ends_with('\n')),
            // 普通文本或通用 AST 边界并不代表命名定义。
            context_header: None,
        }
    }
}

impl SmartChunker {
    pub fn chunk(content: &str, file_ext: &str) -> Vec<CodeChunk> {
        super::tree_sitter_chunker::chunk_with_tree_sitter(content, file_ext)
    }
}

/// 文本回退优先段落、行边界，超长行只在 UTF-8 字符边界切分。
/// 只切原文，不重建、重叠或丢弃空白；仅空输入不产生分块。
pub(super) fn chunk_text(content: &str) -> Vec<CodeChunk> {
    const MAX_CHUNK_BYTES: usize = 1024;
    let mut chunks = Vec::new();
    let mut remaining = content;
    let mut start_line = 1;

    while !remaining.is_empty() {
        let mut end = remaining.len().min(MAX_CHUNK_BYTES);
        while !remaining.is_char_boundary(end) {
            end -= 1;
        }
        if end < remaining.len() {
            let window = &remaining[..end];
            // 空行分隔符留在前一块，CRLF 与 LF 均不改写。
            let paragraph = window
                .rfind("\n\n")
                .map(|byte| byte + 2)
                .into_iter()
                .chain(window.rfind("\r\n\r\n").map(|byte| byte + 4))
                .max();
            if let Some(boundary) = paragraph {
                end = boundary;
            } else if let Some(newline) = window.rfind('\n') {
                end = newline + 1;
            }
        }
        let text = &remaining[..end];
        let chunk = CodeChunk::from_text(text, start_line);
        start_line = chunk.end_line + usize::from(text.ends_with('\n'));
        chunks.push(chunk);
        remaining = &remaining[end..];
    }

    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_extension_preserves_all_content() {
        let source = "\nfirst  line\r\n\n第二行\n \n";
        let chunks = SmartChunker::chunk(source, "unknown-extension");
        assert_eq!(chunks, chunk_text(source));
        assert_eq!(
            chunks
                .iter()
                .map(|chunk| chunk.content.as_str())
                .collect::<String>(),
            source
        );
        assert_eq!((chunks[0].start_line, chunks[0].end_line), (1, 5));
    }

    #[test]
    fn empty_and_whitespace_files_are_distinct() {
        for ext in ["rs", "txt", "unknown-extension"] {
            assert!(SmartChunker::chunk("", ext).is_empty());
            let source = " \n\t\r\n\n";
            let chunks = SmartChunker::chunk(source, ext);
            assert_eq!(chunks.len(), 1);
            assert_eq!(chunks[0].content, source);
            assert_eq!((chunks[0].start_line, chunks[0].end_line), (1, 3));
        }
    }

    #[test]
    fn text_chunks_prefer_paragraphs_without_rebuilding_them() {
        for newline in ["\n", "\r\n"] {
            let paragraph = format!("{}{}{}", "é".repeat(200), newline, newline);
            let source = format!("{paragraph}{}", "next line\n".repeat(90));
            let chunks = chunk_text(&source);
            assert_eq!(chunks[0].content, paragraph);
            assert_eq!((chunks[0].start_line, chunks[0].end_line), (1, 2));
            assert_eq!(chunks[1].start_line, 3);
            assert_eq!(
                chunks
                    .iter()
                    .map(|chunk| chunk.content.as_str())
                    .collect::<String>(),
                source
            );
            assert!(chunks.iter().all(|chunk| chunk.context_header.is_none()));
        }
    }

    #[test]
    fn text_chunks_preserve_unicode_and_exact_lines() {
        let source = format!("{}\r\n\n{}\n", "中🙂".repeat(1000), "é".repeat(3000));
        let chunks = SmartChunker::chunk(&source, "unknown-extension");
        assert!(chunks.len() > 2);
        let mut offset = 0;
        for chunk in &chunks {
            assert!(!chunk.content.is_empty());
            assert!(chunk.content.len() <= 1024);
            let end = offset + chunk.content.len();
            assert_eq!(chunk.content, source[offset..end]);
            let line_at = |byte| {
                1 + source.as_bytes()[..byte]
                    .iter()
                    .filter(|&&b| b == b'\n')
                    .count()
            };
            assert_eq!(chunk.start_line, line_at(offset));
            assert_eq!(chunk.end_line, line_at(end - 1));
            offset = end;
        }
        assert_eq!(offset, source.len());
    }
}
