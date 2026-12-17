//! 检索质量基线 —— 给 context 引擎的改造提供可复现的度量。
//!
//! 为什么需要它：context 引擎的每次改造（分块策略、召回通道、重排信号）
//! 都是「感觉变好了」式的调整，没有基线就无法区分「真的更准」和
//! 「碰巧在这次手测的问题上更好」。这里用一个小而确定的合成语料，
//! 把「召回」这件事变成可断言的数字。
//!
//! 语料刻意包含两类难点：
//! - **跨语言**：代码里的标识符是英文（`handle_error`），而提问是中文
//!   （「错误处理」）。这类查询在纯字面检索下必然零命中。
//! - **同义改写**：提问用的词和代码里的词不一样（提问「重试」，代码
//!   `retry_backoff`）。这类查询靠字面匹配也命中不了。
//!
//! 这两类恰好是真实使用中最常见的形态，也正是纯词法检索的短板所在。

use super::chunking::CodeChunk;
use super::search_engine::{is_cjk_char, SearchEngine};

/// 构造一条 chunk。
fn chunk(_path: &str, header: &str, content: &str, start_line: usize) -> CodeChunk {
    CodeChunk {
        content: content.to_string(),
        start_line,
        end_line: start_line + content.lines().count(),
        context_header: Some(header.to_string()),
    }
}

/// 一份小而全的合成语料。
///
/// 每个条目：(文件路径, 上下文头, 内容, 期望被召回的查询)
fn corpus() -> Vec<(String, CodeChunk)> {
    vec![
        (
            "src/http/error.rs".to_string(),
            chunk(
                "src/http/error.rs",
                "fn handle_error(err: &Error) -> Response",
                "pub fn handle_error(err: &Error) -> Response {\n    let status = match err.kind() {\n        ErrorKind::NotFound => 404,\n        ErrorKind::Invalid => 400,\n    };\n    Response::new(status)\n}",
                10,
            ),
        ),
        (
            "src/net/retry.rs".to_string(),
            chunk(
                "src/net/retry.rs",
                "fn retry_backoff(attempts: u32) -> Duration",
                "pub fn retry_backoff(attempts: u32) -> Duration {\n    let exp = 2u64.pow(attempts);\n    Duration::from_millis(BASE_MS * exp)\n}",
                5,
            ),
        ),
        (
            "src/auth/limiter.rs".to_string(),
            chunk(
                "src/auth/limiter.rs",
                "fn rate_limit(key: &str) -> bool",
                "pub fn rate_limit(key: &str) -> bool {\n    let bucket = BUCKETS.entry(key).or_default();\n    bucket.count < MAX_PER_MINUTE\n}",
                20,
            ),
        ),
        (
            "src/auth/token.rs".to_string(),
            chunk(
                "src/auth/token.rs",
                "fn verify_token(raw: &str) -> Claims",
                "pub fn verify_token(raw: &str) -> Claims {\n    let decoded = decode_segment(raw)?;\n    Claims::from(decoded)\n}",
                3,
            ),
        ),
        (
            "src/db/pool.rs".to_string(),
            chunk(
                "src/db/pool.rs",
                "fn acquire_connection(pool: &Pool) -> Connection",
                "pub fn acquire_connection(pool: &Pool) -> Connection {\n    pool.try_get().expect(\"pool exhausted\")\n}",
                42,
            ),
        ),
        // 中文注释 —— 中文查询应当能命中中文注释里的内容。
        // 这是 CJK 分词的直接价值：以前「错误处理」整段是一个 token，
        // 查「错误」永远命中不了这里。
        (
            "src/http/handler.rs".to_string(),
            chunk(
                "src/http/handler.rs",
                "fn dispatch(req: Request) -> Response",
                "// 统一错误处理入口：把内部异常翻译成对外的 HTTP 响应\npub fn dispatch(req: Request) -> Response {\n    match route(req) {\n        Ok(v) => ok(v),\n        Err(e) => error_response(e),\n    }\n}",
                3,
            ),
        ),
    ]
}

fn engine_with_corpus() -> SearchEngine {
    let mut engine = SearchEngine::new();
    for (path, ch) in corpus() {
        engine.add_document(path, vec![ch]);
    }
    engine
}

/// 只有英文代码、**不含任何中文注释**的语料。
///
/// 用来验证跨语言召回的硬边界：索引里没有 CJK token 时，中文查询切出来的
/// 词在倒排表里全部查无此人，共现扩展也没有采样起点，引擎无从召回。
fn english_only_engine() -> SearchEngine {
    let mut engine = SearchEngine::new();
    for (path, ch) in corpus() {
        let header = ch.context_header.clone().unwrap_or_default();
        let has_cjk = ch.content.chars().chain(header.chars()).any(is_cjk_char);
        if !has_cjk {
            engine.add_document(path, vec![ch]);
        }
    }
    engine
}

/// 查询 → 期望命中的文件路径片段。
struct Case {
    query: &'static str,
    expect: &'static str,
    why: &'static str,
}

fn cases() -> Vec<Case> {
    vec![
        Case {
            query: "handle_error",
            expect: "error.rs",
            why: "标识符直接命中 —— 这是词法检索的主场",
        },
        Case {
            query: "error handling",
            expect: "error.rs",
            why: "英文短语，标识符被拆成 handle/error 两个 token",
        },
        Case {
            query: "retry backoff",
            expect: "retry.rs",
            why: "英文同义改写，token 与标识符一致",
        },
        Case {
            query: "rate limit",
            expect: "limiter.rs",
            why: "英文关键词",
        },
        Case {
            query: "错误处理",
            expect: "error.rs",
            why: "中文提问 + 英文代码 —— 跨语言召回",
        },
        Case {
            query: "重试",
            expect: "retry.rs",
            why: "中文近义词与英文标识符不对应",
        },
        Case {
            query: "限流",
            expect: "limiter.rs",
            why: "中文术语 vs 英文 rate_limit",
        },
        Case {
            query: "错误处理",
            expect: "handler.rs",
            why: "中文查询命中中文注释 —— CJK 分词的直接价值",
        },
    ]
}

/// 跑一遍所有用例，返回 (总命中数, 用例数, 明细)。
fn run_cases(engine: &SearchEngine) -> (usize, usize, Vec<(String, bool, String)>) {
    let mut hits = 0usize;
    let mut detail = Vec::new();
    for case in cases() {
        let results = engine.search(case.query, 10);
        let got = results.iter().any(|r| r.file_path.contains(case.expect));
        if got {
            hits += 1;
        }
        detail.push((case.query.to_string(), got, case.why.to_string()));
    }
    (hits, cases().len(), detail)
}

/// 基线：英文查询应当基本全中。
///
/// 这条断言锁的是「别把已经能用的搞坏」——它是改造的底线，不是目标。
#[test]
fn english_queries_recall_their_targets() {
    let engine = engine_with_corpus();
    let (hits, total, detail) = run_cases(&engine);
    let english: Vec<_> = detail.iter().filter(|(q, _, _)| q.is_ascii()).collect();
    let english_hits = english.iter().filter(|(_, ok, _)| *ok).count();
    assert_eq!(
        english_hits,
        english.len(),
        "英文查询回退了：\n  {}",
        english
            .iter()
            .filter(|(_, ok, _)| !*ok)
            .map(|(q, _, why)| format!("{q}（{why}）"))
            .collect::<Vec<_>>()
            .join("\n  ")
    );
    let _ = (hits, total);
}

/// 中文查询命中**中文注释** —— CJK 分词的价值所在。
///
/// 以前「错误处理」整段被切成**一个** token，于是查「错误处理」只能命中
/// 原文里逐字连续写下的那一串；代码里写「错误」「处理」两处就永远搜不到。
/// bigram 切分之后，中文查询能命中中文注释。
#[test]
fn chinese_query_reaches_chinese_comment() {
    let engine = engine_with_corpus();
    let results = engine.search("错误处理", 10);
    assert!(
        results.iter().any(|r| r.file_path.ends_with("handler.rs")),
        "中文查询应能命中中文注释；实际结果：{:?}",
        results.iter().map(|r| &r.file_path).collect::<Vec<_>>()
    );
}

/// 中文查询在**纯英文索引**里必然零召回 —— 这是词法检索的硬边界，不是缺陷。
///
/// 索引里没有 CJK token 时，「错误处理」切出的整串/bigram/单字在倒排表里
/// 全部查无此人，共现扩展也没有采样起点，引擎无从召回。跨语言召回必须由
/// **改写层**负责（`agent::tool_routing::query_rewrite`：一次极小的 LLM 调用
/// 把中文需求译成英文标识符，并用仓库真实标识符做词表锚点），引擎不参与。
///
/// 这条断言锁的是分层契约：一旦有人为了「让某个用例变绿」把 embedding 或
/// 翻译塞进引擎，纯英文索引上的中文查询就不再是零结果 —— 引擎必须保持纯词法。
///
/// 注意：语料里**有**中文注释时，引擎确实可能顺带召回英文标识符 —— 那不是
/// 跨语言理解，而是共现扩展（`expand_query_terms`）：中文注释所在的 chunk 被
/// 采样后，chunk 里的 `error` 等英文 token 进入扩展词表，于是命中 `error.rs`。
/// 那是偶然的、依赖语料形态的桥（同一份语料里 `pub`/`let` 这类通用 token 还会
/// 把其余文件一并带出来），不构成契约，所以这里只断言硬边界。
#[test]
fn chinese_query_cannot_reach_english_identifiers_without_cjk_in_the_index() {
    let engine = english_only_engine();
    assert!(
        !engine.has_cjk_token(),
        "前置条件：这份语料必须不含任何 CJK token"
    );
    let results = engine.search("错误处理", 10);
    assert!(
        results.is_empty(),
        "纯英文索引上的中文查询必须零召回，跨语言召回属于改写层；实际结果：{:?}",
        results.iter().map(|r| &r.file_path).collect::<Vec<_>>()
    );
}

/// 改写层产出的英文检索词，引擎必须接得住。
///
/// 跨语言召回分两层：改写层把中文需求译成英文标识符（判定与解析见
/// `agent::tool_routing::query_rewrite` 的 `chinese_requests_need_a_rewrite`
/// 和 `parses_numbered_and_quoted_answers`），引擎负责对这些词做词法召回。
/// 这里不真调 LLM：改写结果用改写层会产出的词（`handle_error`）代替，
/// 验证的是「改写之后引擎接得住」这一环。
#[test]
fn rewritten_terms_reach_the_english_identifier() {
    let engine = engine_with_corpus();
    let results = engine.search("handle_error error", 10);
    assert!(
        results.iter().any(|r| r.file_path.ends_with("error.rs")),
        "改写出的英文检索词必须能被引擎接住；实际结果：{:?}",
        results.iter().map(|r| &r.file_path).collect::<Vec<_>>()
    );
}
