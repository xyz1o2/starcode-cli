//! 搜索只返回有界摘要；优先结构化 API，HTML 后端按固定顺序受控降级。
//! 网络请求、重试和可选正文共享取消信号，失败与真实零结果分开报告。
use crate::core::tools::tools::{
    BaseDeclarativeTool, Kind, ToolError, ToolInvocation, ToolLocation, ToolResult as CoreToolResult,
};
use crate::core::tools::web_fetch::{fetch_page, read_response_limited};
use once_cell::sync::Lazy;
use reqwest::{Client, ClientBuilder, StatusCode};
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;
use tokio::time::{sleep, timeout, Instant};
use tokio_util::sync::CancellationToken;
use url::Url;

type SearchResponse = Result<Vec<SearchResult>, SearchFailure>;
type SearchTask<'a> = Pin<Box<dyn Future<Output = SearchResponse> + Send + 'a>>;
const SEARCH_BUDGET: Duration = Duration::from_secs(35);
const ENGINE_BUDGET: Duration = Duration::from_secs(8);
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

// Global client + UA pool
static CLIENT: Lazy<Client> = Lazy::new(|| {
    ClientBuilder::new()
        .pool_idle_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(10)
        .timeout(Duration::from_secs(25))
        .connect_timeout(Duration::from_secs(10))
        .build()
        .expect("Failed to build reqwest client")
});

static USER_AGENTS: &[&str] = &[
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/132.0.0.0 Safari/537.36",
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36",
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:133.0) Gecko/20100101 Firefox/133.0",
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 14.3; rv:133.0) Gecko/20100101 Firefox/133.0",
];

/// 每条结果给模型的正文摘录长度（字符，不是字节）
const CONTENT_EXCERPT_CHARS: usize = 2000;

/// 搜索时顺带抓取正文的结果条数，默认 0。
///
/// 对标 Claude Code：WebSearch 只回标题 / URL / 摘要，正文由模型自己决定要不要用
/// WebFetch 去取。原来是固定抓前 3 条 —— 一次搜索就变成 3 次额外的整页请求（每次前面
/// 还有 0.5~1.8s 的反爬延迟），用户看到的就是"webfetch 这类一直在触发"，而这最多
/// 6000 字符的正文大多数时候模型压根不需要，纯烧 token。
///
/// 想恢复旧行为：`STAR_WEB_SEARCH_INLINE_PAGES=3`。
fn inline_content_pages() -> usize {
    std::env::var("STAR_WEB_SEARCH_INLINE_PAGES")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0)
        .min(3)
}

fn random_ua() -> &'static str {
    USER_AGENTS
        .choose(&mut rand::rng())
        .unwrap_or(&USER_AGENTS[0])
}

async fn random_delay(min_ms: u64, max_ms: u64) {
    let delay = rand::random::<u64>() % (max_ms - min_ms + 1) + min_ms;
    sleep(Duration::from_millis(delay)).await;
}

/// Simple URL encoding for query strings (percent-encoding)
fn encode_uri_component(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            b' ' => "+".to_string(),
            _ => format!("%{:02X}", b),
        })
        .collect()
}

/// Simple URL decoding for percent-encoded strings
fn decode_uri_component(s: &str) -> String {
    let mut result = String::new();
    let mut chars = s.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            '+' => result.push(' '),
            '%' => {
                let h1 = chars.next();
                let h2 = chars.next();
                if let (Some(h1), Some(h2)) = (h1, h2) {
                    let hex_str = format!("{}{}", h1, h2);
                    if let Ok(byte) = u8::from_str_radix(&hex_str, 16) {
                        result.push(byte as char);
                    } else {
                        result.push('%');
                        result.push(h1);
                        result.push(h2);
                    }
                } else {
                    result.push('%');
                    if let Some(h1) = h1 {
                        result.push(h1);
                    }
                }
            }
            _ => result.push(c),
        }
    }

    result
}

#[derive(Clone)]
pub struct WebSearchTool;

impl WebSearchTool {
    pub fn new() -> Self {
        Self
    }
}

#[derive(Debug, Deserialize)]
pub struct WebSearchParams {
    pub query: String,
    #[serde(default)]
    pub num: Option<u32>,
}

pub struct WebSearchInvocation {
    params: WebSearchParams,
}

#[derive(Debug, Clone)]
struct SearchResult {
    title: String,
    url: String,
    snippet: String,
}

/// Search using Brave Search HTML version (free, no API key required)
async fn search_brave(query: &str, num: u32) -> Result<Vec<SearchResult>> {
    crate::utils::logging::append_debug_log_line(&format!(
        "[web_search] Brave Search started: query='{}', num={}",
        query, num
    ));

    random_delay(600, 2200).await;

    let url = format!(
        "https://search.brave.com/search?q={}",
        encode_uri_component(query)
    );

    let resp = CLIENT
        .get(&url)
        .header("User-Agent", random_ua())
        .send()
        .await
        .context("Brave request failed")?;

    if !resp.status().is_success() {
        return Err(anyhow::anyhow!("Brave HTTP {}", resp.status()));
    }

    let html = resp.text().await.context("Failed to read Brave HTML")?;
    let doc = Html::parse_document(&html);

    // Multiple selector attempts (common structures 2025-2026)
    let selector_patterns = vec![
        // 2025-2026 common structure 1
        (
            r#"article[data-testid="result"]"#,
            r#"[data-testid="result-title"] a"#,
            r#"[data-testid="result-excerpt"]"#,
            r#"[data-testid="result-url"] a[href]"#,
        ),
        // Legacy / variant
        (
            ".snippet, .search-result, article",
            ".snippet-title a, h3 a, .title a",
            ".snippet-description, .snippet-content, .description",
            ".snippet-url a[href], .url a[href]",
        ),
        // Most permissive fallback
        (
            "article, .result, .search-snippet, li",
            "h3 a, .title a, a[href]",
            ".description, .snippet, .content, p",
            "a[href]",
        ),
    ];

    let mut results = vec![];

    for (cont_sel, title_sel, desc_sel, url_sel) in selector_patterns {
        let cont = Selector::parse(cont_sel).expect("valid CSS selector: container");
        let title_s = Selector::parse(title_sel).expect("valid CSS selector: title");
        let desc_s = Selector::parse(desc_sel).expect("valid CSS selector: description");
        let url_s = Selector::parse(url_sel).expect("valid CSS selector: url");

        for elem in doc.select(&cont).take(num as usize) {
            let title = elem
                .select(&title_s)
                .next()
                .map(|e| e.text().collect::<String>().trim().to_string())
                .unwrap_or_default();

            let url = elem
                .select(&url_s)
                .next()
                .and_then(|e| e.value().attr("href"))
                .map(str::to_string)
                .unwrap_or_default();

            // Filter out Brave internal links, keep only real external links
            let url = if url.starts_with("http://") || url.starts_with("https://") {
                url
            } else if url.starts_with("/search")
                || url.starts_with("/ask")
                || url.starts_with("/images")
                || url.starts_with("/news")
                || url.starts_with("/videos")
            {
                // Brave internal search page, skip
                continue;
            } else if url.starts_with("//") {
                // Protocol-relative URL
                format!("https:{}", url)
            } else {
                // Other relative paths, skip
                continue;
            };

            let snippet = elem
                .select(&desc_s)
                .next()
                .map(|e| e.text().collect::<String>().trim().to_string())
                .unwrap_or_default();

            if title.is_empty() || url.is_empty() {
                continue;
            }

            results.push(SearchResult {
                title,
                url,
                snippet,
            });

            if results.len() >= num as usize {
                return Ok(results);
            }
        }

        if !results.is_empty() {
            crate::utils::logging::append_debug_log_line(&format!(
                "[web_search] Brave Search succeeded: {} results",
                results.len()
            ));
            break;
        }
    }

    crate::utils::logging::append_debug_log_line(&format!(
        "[web_search] Brave Search completed: {} total results",
        results.len()
    ));
    Ok(results)
}

impl ToolInvocation for WebSearchInvocation {
    fn get_description(&self) -> String {
        format!("Search web for: {}", self.params.query)
    }

    fn tool_locations(&self) -> Vec<ToolLocation> {
        vec![]
    }

    fn execute(
        &self,
        signal: Option<&tokio_util::sync::CancellationToken>,
        update_output: Option<std::sync::Arc<dyn Fn(String) + Send + Sync>>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<CoreToolResult, Box<dyn std::error::Error>>>
                + Send
                + '_,
        >,
    > {
        let query = self.params.query.clone();
        let num = self.params.num.unwrap_or(5).min(10);
        // CancellationToken 内部是 Arc，clone 代价极低；放进 async block 才能
        // 在返回的 future 里 await 它（trait 签名把 signal 的生命周期挡在了外面）。
        let signal = signal.cloned();

        Box::pin(async move {
            // 离线模式：WebSearch 直接拒绝（对标 Claude Code /network）
            if crate::core::offline::is_offline() {
                crate::utils::logging::append_debug_log_line(
                    "[web_search] Refusing search (offline mode)",
                );
                return Ok(CoreToolResult {
                    llm_content: None,
                    return_display: None,
                    // 提示写在 output 里（error 为空时 output 才是模型看到的那一份），
                    // llm_content 全仓库没人读
                    output: "Web search is unavailable because offline mode is ON. \
                             Do not retry — it stays off until the user runs /network off."
                        .to_string(),
                    error: None,
                    data: None,
                });
            }

            crate::utils::logging::append_debug_log_line(&format!(
                "[web_search] Starting search: query='{}', num={}",
                query, num
            ));

            // 三台引擎并发竞速：谁先返回非空结果就用谁，其余随 select_all 的 drop 立即取消。
            // 原来是 Brave → DuckDuckGo → Startpage 的串行回退链：任一台连不上就要
            // 白等一个 connect_timeout(10s)，三台全挂时一次搜索卡 30s+ 且 Esc 无效
            // —— 这就是"WebSearch 总是卡在那里不动"的根因。
            let progress = |msg: String| {
                crate::utils::logging::append_debug_log_line(&format!("[web_search] {msg}"));
                if let Some(cb) = update_output.as_ref() {
                    cb(msg);
                }
            };
            progress(format!(
                "Searching the web (Brave / DuckDuckGo / Startpage): {query}"
            ));

            let (found, errors) = race_engines(&query, num, signal.as_ref()).await;

            let (search_results, source) = match found {
                Some((results, name)) => (results, name.to_string()),
                None => return Ok(no_results_result(&query, &errors)),
            };

            progress(format!(
                "Used {source} to return {} results",
                search_results.len()
            ));

            crate::utils::logging::append_debug_log_line(&format!(
                "[web_search] Used {} to return {} results",
                source,
                search_results.len()
            ));

            // Format output
            let inline_pages = inline_content_pages();
            let mut output = String::new();
            // 开头就报条数和引擎：这一行既是 UI 里唯一能看到的"到底找到没找到"，也是模型
            // 判断该不该再搜一次的依据
            output.push_str(&format!(
                "Found {} result(s) for \"{}\" via {}.\n\n",
                search_results.len(),
                query,
                source
            ));

            for (i, result) in search_results.iter().enumerate() {
                output.push_str(&format!(
                    "{}. {}\n   URL: {}\n   Snippet: {}\n",
                    i + 1,
                    result.title,
                    result.url,
                    result.snippet
                ));

                // 只在显式开启时才抓正文，见 inline_content_pages
                if i < inline_pages {
                    crate::utils::logging::append_debug_log_line(&format!(
                        "[web_search] Extracting content: {}",
                        result.url
                    ));
                    match fetch_and_extract(&result.url).await {
                        Ok(content) if !content.is_empty() => {
                            // 按字符截断。原来是 `&content[..2000]` —— 抓中文网页时
                            // 2000 字节几乎必然落在某个汉字中间，直接 panic，而工具
                            // 执行没有 catch_unwind 兜底，一崩整个 agent worker 就
                            // 停了：用户看到的是"搜了但系统不知道"。
                            let truncated = crate::utils::string_utils::truncate_chars(
                                &content,
                                CONTENT_EXCERPT_CHARS,
                            );
                            output.push_str(&format!("   Content excerpt: {}\n", truncated));
                        }
                        _ => {
                            crate::utils::logging::append_debug_log_line(&format!(
                                "[web_search] Content extraction failed: {}",
                                result.url
                            ));
                            output.push_str("   (Content extraction failed)\n");
                        }
                    }
                }
                output.push('\n');
            }

            if inline_pages == 0 {
                output.push_str(
                    "These are titles, URLs and snippets only. \
                     Call WebFetch on one of the URLs above if you need a page's full text; \
                     searching again for the same thing will return the same list.\n",
                );
            }

            Ok(CoreToolResult {
                llm_content: None,
                return_display: None,
                output,
                error: None,
                data: None,
            })
        })
    }
}

/// 并发竞速三台引擎，取第一个非空结果。
///
/// 返回 `(结果, 引擎名)`；三台都空或失败时返回 `(None, 失败原因列表)`。
/// 外层若收到取消信号，`select` 丢弃 `race`，三路请求随之 drop，不会继续空转。
async fn race_engines(
    query: &str,
    num: u32,
    signal: Option<&tokio_util::sync::CancellationToken>,
) -> (Option<(Vec<SearchResult>, &'static str)>, Vec<String>) {
    let race = async move {
        race_first_success(vec![
            Box::pin(async move { ("Brave", search_brave(query, num).await) }),
            Box::pin(async move { ("DuckDuckGo", search_duckduckgo(query, num).await) }),
            Box::pin(async move { ("Startpage", search_startpage(query, num).await) }),
        ])
        .await
    };

    match signal {
        Some(token) => tokio::select! {
            _ = token.cancelled() => (None, vec!["aborted by user".to_string()]),
            res = race => res,
        },
        None => race.await,
    }
}

/// 竞速逻辑本体：并发跑所有引擎，返回第一个非空结果；全落空时收集每台的错误。
///
/// 与具体的搜索引擎解耦，这样"三台全挂"这条契约可以用注入的假引擎测，
/// 不必真去连 search.brave.com（那里多半返回 200 + 反爬页面 → Ok(空结果)，
/// 根本走不到 Err 分支，断言"三台都报错"就永远不成立）。
async fn race_first_success<'a>(
    engines: Vec<
        Pin<Box<dyn Future<Output = (&'static str, Result<Vec<SearchResult>>)> + Send + 'a>>,
    >,
) -> (Option<(Vec<SearchResult>, &'static str)>, Vec<String>) {
    let mut engines = engines;
    let mut errors = Vec::new();
    while !engines.is_empty() {
        let ((name, res), _, rest) = select_all(engines).await;
        engines = rest;
        match res {
            Ok(results) if !results.is_empty() => return (Some((results, name)), errors),
            Ok(_) => {} // 引擎给了空结果
            Err(e) => errors.push(format!("{name}: {e:#}")),
        }
    }
    (None, errors)
}

/// 三台引擎全部落空时的返回。
///
/// 区分两种情形：网络不通（三台全报连接错误）和引擎给了空结果（限流 / 查询太窄）。
/// 前者重试一百次都一样，模型应当直接换思路而不是反复试。
fn no_results_result(query: &str, errors: &[String]) -> CoreToolResult {
    crate::utils::logging::append_debug_log_line("[web_search] All engines returned no results");

    let network_down = errors
        .iter()
        .any(|e| e.contains("timed out") || e.contains("connect") || e.contains("dns"));

    let hint = if network_down {
        "All three search engines failed to connect — this network cannot reach \
         search.brave.com / duckduckgo.com / startpage.com (no proxy configured, or they are \
         blocked). Do not retry the same search: it will fail identically. Ask the user to check \
         connectivity or configure a proxy."
    } else {
        "All three engines (Brave, DuckDuckGo, Startpage) came back empty, which usually means \
         the query is too narrow or the engines are rate-limiting. Rephrase before trying again \
         — repeating this exact query will return nothing again."
    };

    let detail = if errors.is_empty() {
        String::new()
    } else {
        format!("\n\nEngine errors:\n{}", errors.join("\n"))
    };

    CoreToolResult {
        llm_content: None,
        return_display: None,
        output: format!("No results for \"{query}\". {hint}{detail}"),
        error: None,
        data: None,
    }
}

/// Search DuckDuckGo HTML version and parse results
async fn search_duckduckgo(query: &str, num: u32) -> Result<Vec<SearchResult>> {
    crate::utils::logging::append_debug_log_line(&format!(
        "[web_search] DuckDuckGo started: query='{}', num={}",
        query, num
    ));

    random_delay(800, 2500).await;

    let url = format!(
        "https://html.duckduckgo.com/html/?q={}",
        encode_uri_component(query)
    );

    let resp = CLIENT
        .get(&url)
        .header("User-Agent", random_ua())
        .send()
        .await
        .context("DDG request failed")?;

    if !resp.status().is_success() {
        return Err(anyhow::anyhow!(
            "DDG HTTP {}: {}",
            resp.status(),
            resp.text().await?
        ));
    }

    let html = resp.text().await?;
    let document = Html::parse_document(&html);

    // DuckDuckGo HTML selectors
    let result_selector = Selector::parse(".result").expect("valid CSS selector: .result");
    let title_selector = Selector::parse(".result__a").expect("valid CSS selector: .result__a");
    let snippet_selector =
        Selector::parse(".result__snippet").expect("valid CSS selector: .result__snippet");
    let url_selector = Selector::parse(".result__url").expect("valid CSS selector: .result__url");

    let mut results = Vec::new();

    for result in document.select(&result_selector).take(num as usize) {
        let title = result
            .select(&title_selector)
            .next()
            .map(|e| e.text().collect::<String>().trim().to_string())
            .unwrap_or_default();

        let url = result
            .select(&title_selector)
            .next()
            .and_then(|e| e.value().attr("href"))
            .map(|s| s.to_string())
            .unwrap_or_default();

        // Clean up DuckDuckGo redirect URLs
        let url = if url.starts_with("//duckduckgo.com/l/") {
            extract_url_from_ddg_redirect(&url)
        } else {
            url
        };

        let snippet = result
            .select(&snippet_selector)
            .next()
            .map(|e| e.text().collect::<String>().trim().to_string())
            .or_else(|| {
                result
                    .select(&url_selector)
                    .next()
                    .map(|e| e.text().collect::<String>().trim().to_string())
            })
            .unwrap_or_default();

        if !title.is_empty() && !url.is_empty() {
            results.push(SearchResult {
                title,
                url,
                snippet,
            });
        }
    }

    crate::utils::logging::append_debug_log_line(&format!(
        "[web_search] DuckDuckGo completed: {} total results",
        results.len()
    ));
    Ok(results)
}

/// Startpage search (privacy proxy for Google results)
async fn search_startpage(query: &str, num: u32) -> Result<Vec<SearchResult>> {
    crate::utils::logging::append_debug_log_line(&format!(
        "[web_search] Startpage started: query='{}', num={}",
        query, num
    ));

    random_delay(1000, 3000).await;

    let url = format!(
        "https://www.startpage.com/do/search?q={}",
        encode_uri_component(query)
    );

    let resp = CLIENT
        .get(&url)
        .header("User-Agent", random_ua())
        .send()
        .await
        .context("Startpage request failed")?;

    if !resp.status().is_success() {
        return Err(anyhow::anyhow!("Startpage HTTP {}", resp.status()));
    }

    let html = resp.text().await?;
    let doc = Html::parse_document(&html);

    let result_sel = Selector::parse(".w-gl__result, .search-result, article")
        .expect("valid CSS selector: result");
    let title_sel =
        Selector::parse(".w-gl__title a, h3 a, .title a").expect("valid CSS selector: title");
    let url_sel =
        Selector::parse(".w-gl__title a, h3 a, a[href]").expect("valid CSS selector: url");
    let desc_sel = Selector::parse(".w-gl__description, .description, p")
        .expect("valid CSS selector: description");

    let mut results = vec![];

    for elem in doc.select(&result_sel).take(num as usize) {
        let title = elem
            .select(&title_sel)
            .next()
            .map(|e| e.text().collect::<String>().trim().to_string())
            .unwrap_or_default();

        let url = elem
            .select(&url_sel)
            .next()
            .and_then(|e| e.value().attr("href"))
            .map(str::to_string)
            .unwrap_or_default();

        let snippet = elem
            .select(&desc_sel)
            .next()
            .map(|e| e.text().collect::<String>().trim().to_string())
            .unwrap_or_default();

        if !title.is_empty() && !url.is_empty() {
            results.push(SearchResult {
                title,
                url,
                snippet,
            });
        }
    }

    crate::utils::logging::append_debug_log_line(&format!(
        "[web_search] Startpage completed: {} total results",
        results.len()
    ));
    Ok(results)
}

/// Extract actual URL from DuckDuckGo redirect URL
fn extract_url_from_ddg_redirect(redirect_url: &str) -> String {
    // URL format: //duckduckgo.com/l/?uddg=ENCODED_URL&rut=...
    if let Some(start) = redirect_url.find("uddg=") {
        let after_uddg = &redirect_url[start + 5..];
        let end = after_uddg.find('&').unwrap_or(after_uddg.len());
        let encoded = &after_uddg[..end];

        // URL decode (DuckDuckGo may double-encode)
        let decoded = decode_uri_component(encoded);
        // Try decoding again in case of double encoding
        let decoded = decode_uri_component(&decoded);
        return decoded;
    }
    redirect_url.to_string()
}

/// Fetch webpage and extract main content using readability
async fn fetch_and_extract(url: &str) -> Result<String> {
    random_delay(500, 1800).await;

    let resp = CLIENT
        .get(url)
        .header("User-Agent", random_ua())
        .send()
        .await
        .context("Page request failed")?;

    if !resp.status().is_success() {
        return Err(anyhow::anyhow!("HTTP {}", resp.status()));
    }

    let html = resp.text().await.context("Failed to read page")?;

    // Prefer readability-rust（外壳会兜住畸形标签引发的 panic，见 readability_safe）
    if let Some(article) = crate::core::tools::readability_safe::extract_article(html.clone()).await
    {
        if let Some(content) = article.content.as_ref() {
            if !content.is_empty() {
                return Ok(clean_content(content));
            }
        }
    }

    // Simple fallback: html2text for full page
    let text = html2text::from_read(html.as_bytes(), 80).unwrap_or_else(|_| html.clone());

    Ok(clean_content(&text))
}

/// 样板行的长度上限（字符）
///
/// cookie 提示条、广告标签这类都很短；真正在讲 cookie 的技术段落不会。原来只要一行里
/// 出现 "cookie" 就整行删掉 —— 搜 HTTP cookie / session 相关资料时正文会被删成骨头，
/// 模型拿不到东西就再搜一次。
const BOILERPLATE_MAX_CHARS: usize = 120;

/// 判断是否是网页样板（广告 / cookie 提示 / 隐私政策）
fn is_boilerplate_line(line: &str) -> bool {
    const MARKERS: &[&str] = &[
        "广告",
        "Advertisement",
        "sponsored",
        "Sponsored",
        "cookie",
        "Cookie",
        "Privacy Policy",
    ];

    if line.chars().count() > BOILERPLATE_MAX_CHARS {
        return false;
    }
    MARKERS.iter().any(|marker| line.contains(marker))
}

/// Cleanup function: remove common ads, tracking text, blank lines, etc.
fn clean_content(text: &str) -> String {
    text.lines()
        .map(str::trim)
        // 按字符数过滤碎行 —— 两个汉字就有 6 字节，按字节算等于放行
        .filter(|line| line.chars().count() > 5 && !is_boilerplate_line(line))
        .collect::<Vec<_>>()
        .join("\n")
}

impl BaseDeclarativeTool for WebSearchTool {
    fn name(&self) -> &str {
        "WebSearch"
    }

    fn display_name(&self) -> &str {
        "Web Search"
    }

    fn description(&self) -> &str {
        "Search the web using Brave, DuckDuckGo, or Startpage (auto fallback). No API key required. Features random UA, anti-bot delays, and ad-filtered content extraction."
    }

    fn parameter_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "The search query."
                },
                "num": {
                    "type": "integer",
                    "description": "Number of results to return (default: 5, max: 10)."
                }
            },
            "required": ["query"]
        })
    }

    fn kind(&self) -> Kind {
        Kind::Search
    }

    // 网络只读：搜索不改本地任何状态（与 WebFetch 同判）。
    fn is_read_only(&self) -> bool {
        true
    }

    fn create_invocation(
        &self,
        params: serde_json::Value,
    ) -> Result<Box<dyn ToolInvocation>, Box<dyn std::error::Error + Send + Sync>> {
        let params: WebSearchParams = serde_json::from_value(params.clone())?;
        Ok(Box::new(WebSearchInvocation { params }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 搜 HTTP cookie 相关资料时，正文段落不能因为出现 "cookie" 就被整段删掉。
    #[test]
    fn prose_about_cookies_survives_cleaning() {
        let prose = "A cookie is a small piece of data that a server sends to a user's web \
                     browser, which the browser may store and send back with later requests to \
                     the same server so that the server can tell requests apart.";
        assert!(prose.chars().count() > BOILERPLATE_MAX_CHARS);
        assert_eq!(clean_content(prose), prose);
    }

    #[test]
    fn short_boilerplate_lines_are_dropped() {
        let text =
            "This site uses cookies.\nAdvertisement\n广告\nPrivacy Policy\nReal content here.";
        let cleaned = clean_content(text);
        assert_eq!(cleaned, "Real content here.");
    }

    /// 碎行过滤按字符算：两个汉字 6 字节，按字节算会被放行。
    #[test]
    fn short_cjk_lines_are_dropped_by_char_count() {
        let cleaned = clean_content("知识点\n上网找的知识点很多很多");
        assert_eq!(cleaned, "上网找的知识点很多很多");
    }

    #[test]
    fn a_long_line_mentioning_ads_is_not_treated_as_boilerplate() {
        let line = format!(
            "Advertisement systems are described in detail here: {}",
            "x".repeat(150)
        );
        assert!(!is_boilerplate_line(&line));
    }

    /// 三台引擎全挂时，竞速必须收集到 3 条错误，且错误信息要让
    /// `no_results_result` 判定为"网络不通"。
    ///
    /// 注意：这条断言**不能**靠真去请求 brave/duckduckgo/startpage 来做——
    /// 这些站点对 CI 出口 IP 通常返回 200 + 反爬页，解析出来是 `Ok(空结果)`，
    /// 于是 `errors` 为空、断言必然失败。改用注入的假引擎测竞速逻辑本体。
    fn fake_result(title: &str) -> SearchResult {
        SearchResult {
            title: title.to_string(),
            url: format!("https://example.test/{title}"),
            snippet: String::new(),
        }
    }

    type Engine = Pin<Box<dyn Future<Output = (&'static str, Result<Vec<SearchResult>>)> + Send>>;

    #[tokio::test]
    async fn race_collects_an_error_per_failed_engine() {
        let engines: Vec<Engine> = vec![
            Box::pin(async {
                (
                    "Brave",
                    Err::<Vec<SearchResult>, _>(anyhow::anyhow!("operation timed out")),
                )
            }),
            Box::pin(async {
                (
                    "DuckDuckGo",
                    Err::<Vec<SearchResult>, _>(anyhow::anyhow!("dns error")),
                )
            }),
            Box::pin(async {
                (
                    "Startpage",
                    Err::<Vec<SearchResult>, _>(anyhow::anyhow!("connection refused")),
                )
            }),
        ];

        let (found, errors) = race_first_success(engines).await;
        assert!(found.is_none(), "engines should all fail");
        assert_eq!(errors.len(), 3, "all three engines should report an error");

        // 三条连接类错误都要能触发 no_results_result 的"网络不通"分支
        let down = no_results_result("q", &errors).output;
        assert!(down.contains("failed to connect"), "{down}");
    }

    /// 空结果不算失败：引擎正常返回空列表时不产生 error 条目。
    #[tokio::test]
    async fn race_empty_results_are_not_errors() {
        let engines: Vec<Engine> = vec![
            Box::pin(async { ("Brave", Ok(vec![])) }),
            Box::pin(async { ("DuckDuckGo", Err(anyhow::anyhow!("boom"))) }),
        ];

        let (found, errors) = race_first_success(engines).await;
        assert!(found.is_none());
        assert_eq!(errors.len(), 1);
    }

    /// 第一个非空结果胜出，返回它而不继续等后面的引擎。
    #[tokio::test]
    async fn race_returns_first_non_empty_result() {
        let engines: Vec<Engine> = vec![
            Box::pin(async {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                ("Slow", Ok(vec![fake_result("slow")]))
            }),
            Box::pin(async { ("Fast", Ok(vec![fake_result("fast")])) }),
        ];

        let (found, errors) = race_first_success(engines).await;
        assert_eq!(
            found.map(|(results, name)| (results[0].title.clone(), name)),
            Some(("fast".to_string(), "Fast"))
        );
        assert!(errors.is_empty());
    }

    /// 取消信号必须立即中断竞速 —— 这是"卡住不动"最关键的一条：Esc 得有反应。
    #[tokio::test]
    async fn race_aborts_on_cancellation() {
        let token = tokio_util::sync::CancellationToken::new();
        let cancelled = token.clone();

        let task =
            tokio::spawn(
                async move { race_engines("starcode-test-cancel", 3, Some(&token)).await },
            );

        // 给竞速一点时间真正起跑，再取消。
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        cancelled.cancel();

        let outcome = tokio::time::timeout(std::time::Duration::from_secs(15), task).await;

        match outcome {
            Ok(Ok((found, errors))) => {
                // 要么被取消（无结果），要么自己快速失败 —— 都行，就是不能挂住。
                assert!(
                    found.is_none(),
                    "cancellation must not leave a dangling result: {found:?}"
                );
                println!("race ended after cancel: {errors:?}");
            }
            Ok(Err(e)) => panic!("join error: {e}"),
            Err(_) => panic!("race did not respond to cancellation within 15s"),
        }
    }

    /// 网络不通和"引擎给了空结果"要给出不同的提示：前者重试无用，后者可以换措辞。
    #[test]
    fn no_results_hint_distinguishes_network_failure_from_empty() {
        let net_err = vec!["Brave: error trying to connect: tcp connect error".to_string()];
        let empty = vec![];

        let net_out = no_results_result("test", &net_err).output;
        let empty_out = no_results_result("test", &empty).output;

        assert!(
            net_out.contains("cannot reach"),
            "network failure hint: {net_out}"
        );
        assert!(
            net_out.contains("Brave:"),
            "should name the failing engine: {net_out}"
        );
        assert!(
            empty_out.contains("too narrow") || empty_out.contains("rate-limiting"),
            "empty-result hint: {empty_out}"
        );
    }
}
