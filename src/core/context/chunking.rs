/// Uses AST boundaries where available, with a lossless text fallback.
pub struct SmartChunker;

#[derive(Debug, Clone, PartialEq)]
pub struct CodeChunk {
    pub content: String,
    /// Inclusive, 1-based source lines occupied by this slice.
    pub start_line: usize,
    pub end_line: usize,
    pub context_header: Option<String>,
}

impl CodeChunk {
    /// `content` is a non-empty, unchanged slice of the source.
    pub(super) fn from_text(content: &str, start_line: usize) -> Self {
        let newlines = content.bytes().filter(|&byte| byte == b'\n').count();
        Self {
            content: content.to_owned(),
            start_line,
            // A trailing newline belongs to the line it terminates, not the next one.
            end_line: start_line + newlines - usize::from(content.ends_with('\n')),
            // Generic AST boundaries do not imply that a node is a named definition.
            context_header: None,
        }
    }
}

impl SmartChunker {
    pub fn chunk(content: &str, file_ext: &str) -> Vec<CodeChunk> {
        super::tree_sitter_chunker::chunk_with_tree_sitter(content, file_ext)
    }
}

/// Language-independent fallback. Keep every byte, prefer line boundaries, and
/// split oversized lines only at UTF-8 character boundaries. Empty input alone
/// produces no chunks; whitespace-only files are still represented.
pub(super) fn chunk_text(content: &str) -> Vec<CodeChunk> {
    const MAX_CHUNK_BYTES: usize = 4096;
    let mut chunks = Vec::new();
    let mut remaining = content;
    let mut start_line = 1;

    while !remaining.is_empty() {
        let mut end = remaining.len().min(MAX_CHUNK_BYTES);
        while !remaining.is_char_boundary(end) {
            end -= 1;
        }
        if end < remaining.len() {
            if let Some(newline) = remaining[..end].rfind('\n') {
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
    fn text_chunks_preserve_unicode_and_exact_lines() {
        let source = format!("{}\r\n\n{}\n", "中🙂".repeat(1000), "é".repeat(3000));
        let chunks = SmartChunker::chunk(&source, "unknown-extension");
        assert!(chunks.len() > 2);
        let mut offset = 0;
        for chunk in &chunks {
            assert!(!chunk.content.is_empty());
            assert!(chunk.content.len() <= 4096);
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
