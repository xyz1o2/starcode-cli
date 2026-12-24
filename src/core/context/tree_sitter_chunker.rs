//! 基于通用 AST 边界无损分块；解析在独立栈线程执行，失败时回退到文本分块。
use super::chunking::{chunk_text, CodeChunk};
use super::symbol::language_for_file;
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use std::collections::HashMap;
use tree_sitter::{Language, Node, Parser, Tree};

/// 按扩展名复用解析器，语法选择统一由 `symbol` 处理。
static PARSER_POOL: Lazy<Mutex<HashMap<String, Parser>>> = Lazy::new(|| Mutex::new(HashMap::new()));

/// 分块行数软上限；不可拆分的 AST 节点允许超出。
const MAX_CHUNK_LINES: usize = 120;

#[cfg(debug_assertions)]
const TREE_SITTER_THREAD_STACK: usize = 8 * 1024 * 1024;
#[cfg(not(debug_assertions))]
const TREE_SITTER_THREAD_STACK: usize = 2 * 1024 * 1024;

/// 按 AST 节点边界分块；保留局部错误附近的有效定义，仅解析失败时回退到文本分块。
///
/// 独立线程和 join 只能隔离 Rust panic，不能拦截 C abort 或栈溢出。
pub fn chunk_with_tree_sitter(content: &str, file_ext: &str) -> Vec<CodeChunk> {
    if content.trim().is_empty() {
        return chunk_text(content);
    }
    let Some(language) = language_for_file(file_ext) else {
        return chunk_text(content);
    };

    let content_owned = content.to_owned();
    let file_ext_owned = file_ext.to_owned();
    let result = std::thread::Builder::new()
        .name("tree-sitter-chunker".into())
        .stack_size(TREE_SITTER_THREAD_STACK)
        .spawn(move || {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                parse_and_chunk(&content_owned, &file_ext_owned, &language)
            }))
            .ok()
            .flatten()
        })
        .ok()
        .and_then(|handle| handle.join().ok())
        .flatten();

    result.unwrap_or_else(|| chunk_text(content))
}

fn parse_and_chunk(content: &str, file_ext: &str, language: &Language) -> Option<Vec<CodeChunk>> {
    let tree = {
        let mut pool = PARSER_POOL.lock();
        if !pool.contains_key(file_ext) {
            let mut parser = Parser::new();
            parser.set_language(language).ok()?;
            pool.insert(file_ext.to_owned(), parser);
        }
        pool.get_mut(file_ext)?.parse(content, None)?
    };
    Some(chunk_from_tree(content, &tree))
}

fn chunk_from_tree(source: &str, tree: &Tree) -> Vec<CodeChunk> {
    let root = tree.root_node();
    if root.named_child_count() == 0 {
        return chunk_text(source);
    }

    let mut boundaries = vec![0];
    for (index, node) in root
        .named_children(&mut root.walk())
        .filter(|node| node.start_byte() < node.end_byte())
        .enumerate()
    {
        if index > 0 {
            boundaries.push(node.start_byte());
        }

        if node.has_error() {
            add_recovered_boundaries(node, &mut boundaries);
        }

        if node_line_count(node) > MAX_CHUNK_LINES {
            let mut group_start_row = node.start_position().row;
            for child in node.named_children(&mut node.walk()) {
                add_inner_boundaries(child, &mut group_start_row, &mut boundaries);
            }
        }
    }
    boundaries.push(source.len());
    boundaries.sort_unstable();
    boundaries.dedup();

    // 直接切取原始字节，把注释、空白和换行保留在相邻节点中，避免重建丢失内容。
    let mut chunks = Vec::new();
    let mut start_line = 1;
    for range in boundaries.windows(2) {
        let text = &source[range[0]..range[1]];
        let mut chunk = CodeChunk::from_text(text, start_line);
        chunk.context_header = context_header(root, source, range[0], range[1]);
        start_line = chunk.end_line + usize::from(text.ends_with('\n'));
        chunks.push(chunk);
    }
    chunks
}

/// 只为符号提取器已知的命名定义生成签名；错误节点与普通表达式没有定义加权。
fn definition_header(node: Node<'_>, source: &str) -> Option<String> {
    if node.has_error()
        || !super::symbol::DEF_KINDS
            .iter()
            .any(|(kind, _)| *kind == node.kind())
        || node
            .child_by_field_name("name")
            .or_else(|| node.child_by_field_name("type"))
            .is_none()
    {
        return None;
    }
    let end = node
        .child_by_field_name("body")
        .map_or(node.end_byte(), |body| body.start_byte());
    Some(source[node.start_byte()..end].trim().to_owned())
}

/// 通过当前切片的首个实质字节找定义祖先，续块继承所属定义而不把语句误标为定义。
fn context_header(root: Node<'_>, source: &str, start: usize, end: usize) -> Option<String> {
    let first = start + source[start..end].len() - source[start..end].trim_start().len();
    if first == end {
        return None;
    }
    let mut current = root.named_descendant_for_byte_range(first, first);
    while let Some(node) = current {
        if let Some(header) = definition_header(node, source) {
            return Some(header);
        }
        // export/decorator 等包装节点通过语法字段指向定义，不把包装本身当成定义。
        for field in ["declaration", "definition"] {
            if let Some(header) = node
                .child_by_field_name(field)
                .and_then(|child| definition_header(child, source))
            {
                return Some(header);
            }
        }
        current = node.parent();
    }
    None
}

/// 错误恢复节点可能包住完整定义；只为有效定义补边界，仍按原始字节切片。
fn add_recovered_boundaries(node: Node<'_>, boundaries: &mut Vec<usize>) {
    for child in node.named_children(&mut node.walk()) {
        if !child.has_error()
            && super::symbol::DEF_KINDS
                .iter()
                .any(|(kind, _)| *kind == child.kind())
        {
            boundaries.extend([child.start_byte(), child.end_byte()]);
        } else if child.has_error() || child.is_error() {
            add_recovered_boundaries(child, boundaries);
        }
    }
}

fn node_line_count(node: Node<'_>) -> usize {
    let start_row = node.start_position().row;
    let end = node.end_position();
    (end.row + usize::from(end.column > 0)).saturating_sub(start_row)
}

fn add_inner_boundaries(node: Node<'_>, group_start_row: &mut usize, boundaries: &mut Vec<usize>) {
    let line_count = node_line_count(node);
    if line_count > MAX_CHUNK_LINES {
        let mut cursor = node.walk();
        let mut children = node
            .named_children(&mut cursor)
            .filter(|child| child.start_byte() < child.end_byte())
            .peekable();
        if children.peek().is_some() {
            for child in children {
                add_inner_boundaries(child, group_start_row, boundaries);
            }
            return;
        }
    }

    let start_row = node.start_position().row;
    let end_row = start_row + line_count;
    if end_row.saturating_sub(*group_start_row) > MAX_CHUNK_LINES && start_row > *group_start_row {
        boundaries.push(node.start_byte());
        *group_start_row = start_row;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_source_slices(source: &str, chunks: &[CodeChunk]) {
        let mut offset = 0;
        for chunk in chunks {
            assert!(!chunk.content.is_empty());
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

    #[test]
    fn ast_chunks_preserve_gaps_and_exact_lines() {
        let source = " \r\nfn café() {}\r\n\r\nfn second() {\r\n    café();\r\n}\r\n\r\n";
        let chunks = chunk_with_tree_sitter(source, "rs");
        assert_eq!(chunks.len(), 2);
        assert_eq!((chunks[0].start_line, chunks[0].end_line), (1, 3));
        assert_eq!((chunks[1].start_line, chunks[1].end_line), (4, 7));
        assert_source_slices(source, &chunks);
    }

    #[test]
    fn ast_siblings_on_one_line_do_not_duplicate_source() {
        let source = "fn one() {} fn two() {}\n";
        let chunks = chunk_with_tree_sitter(source, "rs");
        assert_eq!(chunks.len(), 2);
        assert!(chunks
            .iter()
            .all(|chunk| (chunk.start_line, chunk.end_line) == (1, 1)));
        assert_source_slices(source, &chunks);
    }

    #[test]
    fn large_ast_nodes_split_at_child_boundaries() {
        let source = format!("fn large() {{\n{}}}\n", "    work();\n".repeat(300));
        let chunks = chunk_with_tree_sitter(&source, "rs");
        assert!(chunks.len() >= 3);
        assert!(chunks.len() < 10);
        assert!(chunks
            .iter()
            .all(|chunk| chunk.context_header.as_deref() == Some("fn large()")));
        assert_source_slices(&source, &chunks);
    }

    #[test]
    fn unsupported_grammar_uses_text_fallback() {
        let source = "\nfirst line\n\n第二行\n";
        for ext in ["unknown-extension", "lua"] {
            assert_eq!(chunk_with_tree_sitter(source, ext), chunk_text(source));
        }
    }

    #[test]
    fn definition_headers_use_signatures_not_arbitrary_nodes() {
        for (ext, source, expected) in [
            (
                "rs",
                "pub fn café(\n    value: usize,\n) -> usize { value }\n",
                "pub fn café(\n    value: usize,\n) -> usize",
            ),
            (
                "rs",
                "impl<T> Store<T> { fn get(&self) {} }\n",
                "impl<T> Store<T>",
            ),
            (
                "py",
                "def greet(\n    name: str,\n) -> str:\n    return name\n",
                "def greet(\n    name: str,\n) -> str:",
            ),
            ("py", "class Store(Base):\n    pass\n", "class Store(Base):"),
            ("py", "@cache\ndef greet():\n    pass\n", "def greet():"),
            (
                "ts",
                "export function greet(name: string): string { return name; }\n",
                "function greet(name: string): string",
            ),
            (
                "ts",
                "class Store<T> { get(): void {} }\n",
                "class Store<T>",
            ),
        ] {
            let chunks = chunk_with_tree_sitter(source, ext);
            assert_eq!(chunks.len(), 1, "{ext}: {source}");
            assert_eq!(
                chunks[0].context_header.as_deref(),
                Some(expected),
                "{ext}: {source}"
            );
            assert_source_slices(source, &chunks);
        }
        for (ext, source) in [
            ("rs", "use std::fmt;\n// a comment\n"),
            ("py", "import os\nprint('not a definition')\n"),
            (
                "ts",
                "import { x } from './x';\nexport { x };\nconsole.log(x);\n",
            ),
        ] {
            let chunks = chunk_with_tree_sitter(source, ext);
            assert!(
                chunks.iter().all(|chunk| chunk.context_header.is_none()),
                "{ext}: {source}"
            );
            assert_source_slices(source, &chunks);
        }
    }

    #[test]
    fn local_errors_preserve_valid_definition_headers() {
        for (ext, source, expected) in [
            (
                "rs",
                "fn before() {}\n???\nfn after() {}\n",
                ["fn before()", "fn after()"],
            ),
            (
                "py",
                "def before():\n    pass\n???\ndef after():\n    pass\n",
                ["def before():", "def after():"],
            ),
            (
                "ts",
                "function before() {}\n???\nfunction after() {}\n",
                ["function before()", "function after()"],
            ),
        ] {
            let language = language_for_file(ext).unwrap();
            let chunks = parse_and_chunk(source, ext, &language).unwrap();
            for header in expected {
                assert!(
                    chunks
                        .iter()
                        .any(|chunk| chunk.context_header.as_deref() == Some(header)),
                    "{ext}: missing {header}"
                );
            }
            assert!(chunks
                .iter()
                .filter_map(|chunk| chunk.context_header.as_deref())
                .all(|header| !header.contains('?')));
            assert_source_slices(source, &chunks);
        }
    }

    #[test]
    fn completely_broken_syntax_stays_lossless_without_definition_headers() {
        let source = "\nfn broken( {\n\n???\n";
        let chunks = chunk_with_tree_sitter(source, "rs");
        assert!(chunks.iter().all(|chunk| chunk.context_header.is_none()));
        assert_source_slices(source, &chunks);
    }
}
