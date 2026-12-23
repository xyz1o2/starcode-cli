//! Web 搜索：结构化 API（Exa）优先，HTML 引擎按固定顺序受控降级。
//!
//! 稳定性设计（对标 Exa `/search` 的做法）：
//! - 结果与正文分离：搜索只回标题 / URL / 摘要，正文交给 `WebFetch` 按需取。
//! - 固定优先级而非竞速：同一查询总是先问同一台引擎，失败或被反爬才换下一台，
//!   结果来源可预测。竞速会让同一查询时而来自 Brave 时而来自 DuckDuckGo。
//! - 失败分类：网络不可达 / 被反爬拦截 / 真实零结果 / 取消，四种结论给模型的建议不同，
//!   不会再把"取消"或"一家连不上"说成"查询太窄"。
//! - 有界：单引擎预算、整体预算、响应体上限、下载与正文共享取消信号；
//!   重试只对瞬时错误（超时 / 限流 / 5xx）做一次。
//! - URL 规范化：只保留绝对 HTTP(S) 且无凭据的结果；引擎自身链接丢弃，
//!   DuckDuckGo 重定向包装解开且只解码一次（按字节收集后做 UTF-8 解码）。

use crate::core::tools::tools::{
    BaseDeclarativeTool, Kind, ToolInvocation, ToolLocation, ToolResult as CoreToolResult,
};
use crate::core::tools::web_fetch::{fetch_page, read_response_limited};
use once_cell::sync::Lazy;
use rand::prelude::IndexedRandom;
use reqwest::{Client, ClientBuilder};
use scraper::{Html, Selector};
use serde::Deserialize;
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use url::Url;

/// 一次搜索的总预算（含所有引擎与重试）。
const SEARCH_BUDGET: Duration = Duration::from_secs(35);
/// 单台引擎的预算，超时即视为该引擎不可用并降级。
const ENGINE_BUDGET: Duration = Duration::from_secs(9);
/// 单页正文摘录的字符上限（不是字节）。
const CONTENT_EXCERPT_CHARS: usize = 2000;
/// 摘要的字符上限。
const MAX_SNIPPET_CHARS: usize = 400;
/// 模型可请求的最大结果数。
const MAX_RESULTS: u32 = 10;
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const EXA_ENDPOINT: &str = "https://api.exa.ai/search";
/// 单页内联正文的预算；搜索结果本身已经拿到，正文失败不影响主结果。
const INLINE_PAGE_BUDGET: Duration = Duration::from_secs(20);

static CLIENT: Lazy<Client> = Lazy::new(|| {
    ClientBuilder::new()
        .pool_idle_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(10)
        .timeout(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(8))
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

/// 搜索时顺带抓取正文的结果条数，默认 0。
///
/// 搜索只回标题 / URL / 摘要，正文由模型自己决定要不要用 `WebFetch` 去取。
/// 固定抓前 3 条会让一次搜索变成 3 次整页请求，而那几千字符正文大多数时候模型并不需要。
/// 想恢复旧行为：`STAR_WEB_SEARCH_INLINE_PAGES=3`。
fn inline_content_pages() -> usize {
    std::env::var("STAR_WEB_SEARCH_INLINE_PAGES")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(0)
        .min(3)
}

fn random_ua() -> &'static str {
    USER_AGENTS
        .choose(&mut rand::rng())
        .unwrap_or(&USER_AGENTS[0])
}

/// 反爬抖动：保留一点随机性，但不再让每次搜索白等 1~3 秒。
async fn jitter() {
    let delay = 120 + rand::random::<u64>() % 260;
    sleep(Duration::from_millis(delay)).await;
}

#[derive(Clone)]
pub struct WebSearchTool;

impl Default for WebSearchTool {
    fn default() -> Self {
        Self::new()
    }
}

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

#[derive(Debug, Clone, PartialEq, Eq)]
struct SearchResult {
    title: String,
    url: String,
    snippet: String,
}

/// 失败种类：决定"要不要重试"和"给模型什么建议"。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailureKind {
    /// 单引擎或整体预算耗尽。
    Timeout,
    /// 连接 / DNS / TLS 失败。
    Network,
    /// 429：限流。
    RateLimited,
    /// 反爬挑战页或 403。
    Blocked,
    /// 其他非成功状态（含 5xx）。
    Http,
    /// 响应不是可解析的搜索结果。
    Parse,
    /// 凭据无效（Exa）。
    Auth,
    /// 引擎正常应答但没有结果。
    Empty,
}

impl FailureKind {
    /// 只有瞬时错误值得重试一次；反爬与凭据问题重试只会再被拦一次。
    fn is_transient(self) -> bool {
        matches!(self, Self::Timeout | Self::RateLimited | Self::Http)
    }

    fn is_network(self) -> bool {
        matches!(self, Self::Timeout | Self::Network)
    }

    fn is_blocked(self) -> bool {
        matches!(self, Self::RateLimited | Self::Blocked | Self::Auth)
    }

    fn label(self) -> &'static str {
        match self {
            Self::Timeout => "timed out",
            Self::Network => "connection failed",
            Self::RateLimited => "rate limited",
            Self::Blocked => "blocked by anti-bot",
            Self::Http => "http error",
            Self::Parse => "unparseable response",
            Self::Auth => "credentials rejected",
            Self::Empty => "no results",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EngineFailure {
    engine: &'static str,
    kind: FailureKind,
    detail: String,
}

impl EngineFailure {
    fn new(engine: &'static str, kind: FailureKind, detail: impl Into<String>) -> Self {
        Self {
            engine,
            kind,
            detail: detail.into(),
        }
    }

    fn describe(&self) -> String {
        if self.detail.is_empty() {
            format!("{}: {}", self.engine, self.kind.label())
        } else {
            format!("{}: {} ({})", self.engine, self.kind.label(), self.detail)
        }
    }
}

fn log(message: impl AsRef<str>) {
    crate::utils::logging::append_debug_log_line(&format!("[web_search] {}", message.as_ref()));
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    crate::utils::string_utils::truncate_chars(text, max_chars)
}

/// 只接受绝对 HTTP(S)、带主机、无凭据的结果链接；引擎自身域名一律丢弃。
fn normalize_result_url(raw: &str, engine_host: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = if trimmed.starts_with("//") {
        format!("https:{trimmed}")
    } else {
        trimmed.to_string()
    };
    let mut url = Url::parse(&candidate).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    if host == engine_host || host.ends_with(&format!(".{engine_host}")) {
        return None;
    }
    url.set_fragment(None);
    Some(url.to_string())
}

/// 解开 DuckDuckGo 的 `/l/?uddg=...` 包装。
///
/// 用 `Url::query_pairs` 做**一次**百分号解码（按字节收集后 UTF-8 解码），
/// 不再逐字节转 `char`，也不再无条件解两次 —— 那会把 `%25` 之类本应保留的转义改掉。
fn unwrap_ddg_redirect(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let candidate = if trimmed.starts_with("//") {
        format!("https:{trimmed}")
    } else if trimmed.starts_with('/') {
        format!("https://duckduckgo.com{trimmed}")
    } else {
        trimmed.to_string()
    };
    let url = Url::parse(&candidate).ok()?;
    if !url.path().starts_with("/l/") {
        return None;
    }
    url.query_pairs()
        .find(|(key, _)| key == "uddg")
        .map(|(_, value)| value.into_owned())
}

/// 先过滤再截断：前几个容器无效时，后面的有效结果仍能补足请求的条数。
fn finalize_results(candidates: Vec<SearchResult>, num: u32) -> Vec<SearchResult> {
    let mut seen = HashSet::new();
    let mut results = Vec::new();
    for mut result in candidates {
        if result.title.is_empty() || result.url.is_empty() {
            continue;
        }
        if !seen.insert(result.url.clone()) {
            continue;
        }
        result.title = collapse_whitespace(&result.title);
        result.snippet = truncate_chars(&collapse_whitespace(&result.snippet), MAX_SNIPPET_CHARS);
        results.push(result);
        if results.len() >= num as usize {
            break;
        }
    }
    results
}

fn element_text(element: &scraper::ElementRef<'_>, selector: &Selector) -> String {
    element
        .select(selector)
        .map(|node| node.text().collect::<String>())
        .map(|text| collapse_whitespace(&text))
        .find(|text| !text.is_empty())
        .unwrap_or_default()
}

fn element_href(element: &scraper::ElementRef<'_>, selectors: &[&Selector]) -> Option<String> {
    selectors.iter().find_map(|selector| {
        element
            .select(selector)
            .filter_map(|node| node.value().attr("href"))
            .map(str::trim)
            .find(|href| !href.is_empty())
            .map(str::to_string)
    })
}

fn extract_result(
    element: &scraper::ElementRef<'_>,
    title_selector: &Selector,
    link_selectors: &[&Selector],
    desc_selector: &Selector,
    engine_host: &str,
) -> Option<SearchResult> {
    let href = element_href(element, link_selectors)?;
    let url = normalize_result_url(&href, engine_host)?;
    let title = element_text(element, title_selector);
    if title.is_empty() {
        return None;
    }
    Some(SearchResult {
        title,
        url,
        snippet: element_text(element, desc_selector),
    })
}

/// 反爬挑战页：HTTP 200 但没有任何结果，且正文带挑战特征。
fn looks_like_challenge(html: &str) -> bool {
    const MARKERS: &[&str] = &[
        "captcha",
        "are you a robot",
        "unusual traffic",
        "verify you are human",
        "cf-chl-bypass",
        "challenge-platform",
        "enable javascript and cookies to continue",
    ];
    let lower = html.to_ascii_lowercase();
    MARKERS.iter().any(|marker| lower.contains(marker))
}

fn build_search_url(base: &str, param: &str, query: &str) -> Result<String, EngineFailure> {
    let mut url = Url::parse(base)
        .map_err(|error| EngineFailure::new("url", FailureKind::Parse, error.to_string()))?;
    url.query_pairs_mut().append_pair(param, query);
    Ok(url.to_string())
}

/// 搜索页抓取：状态码分类 + 有界读取；错误里不带响应正文，也不带完整 URL。
async fn fetch_search_page(engine: &'static str, url: &str) -> Result<String, EngineFailure> {
    let response = CLIENT
        .get(url)
        .header("User-Agent", random_ua())
        .header("Accept", "text/html,application/xhtml+xml")
        .header("Accept-Language", "en-US,en;q=0.9")
        .send()
        .await
        .map_err(|error| {
            let kind = if error.is_timeout() {
                FailureKind::Timeout
            } else {
                FailureKind::Network
            };
            log(format!("{engine} request failed: {error}"));
            EngineFailure::new(engine, kind, "")
        })?;

    let status = response.status();
    match status.as_u16() {
        429 => {
            return Err(EngineFailure::new(
                engine,
                FailureKind::RateLimited,
                "HTTP 429",
            ))
        }
        403 => return Err(EngineFailure::new(engine, FailureKind::Blocked, "HTTP 403")),
        code if !status.is_success() => {
            return Err(EngineFailure::new(
                engine,
                FailureKind::Http,
                format!("HTTP {code}"),
            ))
        }
        _ => {}
    }

    read_response_limited(response, MAX_RESPONSE_BYTES)
        .await
        .map_err(|error| EngineFailure::new(engine, FailureKind::Parse, error.message))
}

fn parse_brave(html: &str, num: u32) -> Vec<SearchResult> {
    const PATTERNS: &[(&str, &str, &str, &str)] = &[
        (
            r#"article[data-testid="result"]"#,
            r#"[data-testid="result-title"]"#,
            r#"[data-testid="result-excerpt"]"#,
            r#"[data-testid="result-title"] a[href], [data-testid="result-url"] a[href]"#,
        ),
        (
            ".snippet, .search-result, article",
            ".snippet-title, h3, .title",
            ".snippet-description, .snippet-content, .description",
            ".snippet-title a[href], h3 a[href], .title a[href], .snippet-url a[href], .url a[href]",
        ),
        (
            "article, .result, .search-snippet",
            "h3, .title",
            ".description, .snippet, .content, p",
            "h3 a[href], .title a[href], a[href]",
        ),
    ];

    let document = Html::parse_document(html);
    for (container, title, desc, link) in PATTERNS {
        let (Ok(container_selector), Ok(title_selector), Ok(desc_selector), Ok(link_selector)) = (
            Selector::parse(container),
            Selector::parse(title),
            Selector::parse(desc),
            Selector::parse(link),
        ) else {
            continue;
        };
        let candidates = document
            .select(&container_selector)
            .filter_map(|element| {
                extract_result(
                    &element,
                    &title_selector,
                    &[&link_selector],
                    &desc_selector,
                    "search.brave.com",
                )
            })
            .collect::<Vec<_>>();
        let results = finalize_results(candidates, num);
        if !results.is_empty() {
            return results;
        }
    }
    Vec::new()
}

fn parse_duckduckgo(html: &str, num: u32) -> Vec<SearchResult> {
    let document = Html::parse_document(html);
    let (
        Ok(result_selector),
        Ok(title_selector),
        Ok(link_selector),
        Ok(snippet_selector),
        Ok(url_selector),
    ) = (
        Selector::parse(".result"),
        Selector::parse(".result__a"),
        Selector::parse(".result__a[href]"),
        Selector::parse(".result__snippet"),
        Selector::parse(".result__url"),
    )
    else {
        return Vec::new();
    };

    let candidates = document
        .select(&result_selector)
        .filter_map(|element| {
            let href = element_href(&element, &[&link_selector])?;
            let target = unwrap_ddg_redirect(&href).unwrap_or(href);
            let url = normalize_result_url(&target, "duckduckgo.com")?;
            let title = element_text(&element, &title_selector);
            if title.is_empty() {
                return None;
            }
            let snippet = {
                let text = element_text(&element, &snippet_selector);
                if text.is_empty() {
                    element_text(&element, &url_selector)
                } else {
                    text
                }
            };
            Some(SearchResult {
                title,
                url,
                snippet,
            })
        })
        .collect::<Vec<_>>();
    finalize_results(candidates, num)
}

fn parse_startpage(html: &str, num: u32) -> Vec<SearchResult> {
    let document = Html::parse_document(html);
    let (Ok(result_selector), Ok(title_selector), Ok(link_selector), Ok(desc_selector)) = (
        Selector::parse(".w-gl__result, .search-result, article"),
        Selector::parse(".w-gl__title, h3, .title"),
        Selector::parse(".w-gl__title a[href], h3 a[href], .title a[href]"),
        Selector::parse(".w-gl__description, .description, p"),
    ) else {
        return Vec::new();
    };

    let candidates = document
        .select(&result_selector)
        .filter_map(|element| {
            extract_result(
                &element,
                &title_selector,
                &[&link_selector],
                &desc_selector,
                "startpage.com",
            )
        })
        .collect::<Vec<_>>();
    finalize_results(candidates, num)
}

fn engine_outcome(
    engine: &'static str,
    html: &str,
    parsed: Vec<SearchResult>,
) -> Result<Vec<SearchResult>, EngineFailure> {
    if parsed.is_empty() && looks_like_challenge(html) {
        return Err(EngineFailure::new(
            engine,
            FailureKind::Blocked,
            "challenge page",
        ));
    }
    Ok(parsed)
}

async fn search_brave(query: &str, num: u32) -> Result<Vec<SearchResult>, EngineFailure> {
    let url = build_search_url("https://search.brave.com/search", "q", query)
        .map_err(|failure| EngineFailure::new("Brave", failure.kind, failure.detail))?;
    jitter().await;
    let html = fetch_search_page("Brave", &url).await?;
    engine_outcome("Brave", &html, parse_brave(&html, num))
}

async fn search_duckduckgo(query: &str, num: u32) -> Result<Vec<SearchResult>, EngineFailure> {
    let url = build_search_url("https://html.duckduckgo.com/html/", "q", query)
        .map_err(|failure| EngineFailure::new("DuckDuckGo", failure.kind, failure.detail))?;
    jitter().await;
    let html = fetch_search_page("DuckDuckGo", &url).await?;
    engine_outcome("DuckDuckGo", &html, parse_duckduckgo(&html, num))
}

async fn search_startpage(query: &str, num: u32) -> Result<Vec<SearchResult>, EngineFailure> {
    let url = build_search_url("https://www.startpage.com/do/search", "q", query)
        .map_err(|failure| EngineFailure::new("Startpage", failure.kind, failure.detail))?;
    jitter().await;
    let html = fetch_search_page("Startpage", &url).await?;
    engine_outcome("Startpage", &html, parse_startpage(&html, num))
}

/// Exa 凭据：只在显式配置时启用，缺失就完全走 HTML 引擎。
fn exa_api_key() -> Option<String> {
    std::env::var("EXA_API_KEY")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Exa 请求体：自然语言查询 + `contents.highlights`，让摘要长度跟着相关性走。
fn build_exa_request(query: &str, num: u32) -> serde_json::Value {
    serde_json::json!({
        "query": query,
        "type": "auto",
        "numResults": num,
        "contents": { "highlights": true },
    })
}

#[derive(Debug, Deserialize)]
struct ExaResponse {
    #[serde(default)]
    results: Vec<ExaResult>,
}

#[derive(Debug, Deserialize)]
struct ExaResult {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    highlights: Vec<String>,
    #[serde(default)]
    text: Option<String>,
}

fn url_host(url: &str) -> Option<String> {
    Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_string))
}

fn parse_exa_response(body: &str, num: u32) -> Result<Vec<SearchResult>, String> {
    let parsed: ExaResponse =
        serde_json::from_str(body).map_err(|error| format!("invalid Exa response ({error})"))?;
    let candidates = parsed
        .results
        .into_iter()
        .filter_map(|item| {
            let url = normalize_result_url(item.url.as_deref()?, "exa.ai")?;
            let title = {
                let raw = collapse_whitespace(item.title.as_deref().unwrap_or_default());
                if raw.is_empty() {
                    url_host(&url).unwrap_or_else(|| url.clone())
                } else {
                    raw
                }
            };
            let snippet = if item.highlights.is_empty() {
                collapse_whitespace(item.text.as_deref().unwrap_or_default())
            } else {
                collapse_whitespace(&item.highlights.join(" "))
            };
            Some(SearchResult {
                title,
                url,
                snippet,
            })
        })
        .collect::<Vec<_>>();
    Ok(finalize_results(candidates, num))
}

async fn search_exa(query: &str, num: u32, key: &str) -> Result<Vec<SearchResult>, EngineFailure> {
    let response = CLIENT
        .post(EXA_ENDPOINT)
        .header("x-api-key", key)
        .header("Content-Type", "application/json")
        .json(&build_exa_request(query, num))
        .send()
        .await
        .map_err(|error| {
            let kind = if error.is_timeout() {
                FailureKind::Timeout
            } else {
                FailureKind::Network
            };
            // 不记录 key，也不记录完整错误（可能带请求头）。
            log(format!("Exa request failed: {}", error.is_timeout()));
            EngineFailure::new("Exa", kind, "")
        })?;

    let status = response.status();
    match status.as_u16() {
        401 | 403 => {
            return Err(EngineFailure::new(
                "Exa",
                FailureKind::Auth,
                format!("HTTP {}", status.as_u16()),
            ))
        }
        429 => {
            return Err(EngineFailure::new(
                "Exa",
                FailureKind::RateLimited,
                "HTTP 429",
            ))
        }
        code if !status.is_success() => {
            return Err(EngineFailure::new(
                "Exa",
                FailureKind::Http,
                format!("HTTP {code}"),
            ))
        }
        _ => {}
    }

    let body = read_response_limited(response, MAX_RESPONSE_BYTES)
        .await
        .map_err(|error| EngineFailure::new("Exa", FailureKind::Parse, error.message))?;
    parse_exa_response(&body, num)
        .map_err(|detail| EngineFailure::new("Exa", FailureKind::Parse, detail))
}

type EngineFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Vec<SearchResult>, EngineFailure>> + Send + 'a>>;

/// 只对瞬时错误重试一次；反爬与凭据问题重试只会再被拦一次。
async fn with_retry<T, F, Fut>(mut operation: F) -> Result<T, EngineFailure>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, EngineFailure>>,
{
    match operation().await {
        Err(failure) if failure.kind.is_transient() => {
            log(format!(
                "{} failed ({}), retrying once",
                failure.engine,
                failure.kind.label()
            ));
            sleep(Duration::from_millis(600)).await;
            operation().await
        }
        other => other,
    }
}

/// 引擎顺序固定：结构化 API 优先，然后 Brave → DuckDuckGo → Startpage。
fn engine_plan<'a>(
    query: &'a str,
    num: u32,
    exa_key: Option<&'a str>,
) -> Vec<(&'static str, EngineFuture<'a>)> {
    let mut engines: Vec<(&'static str, EngineFuture<'a>)> = Vec::new();
    if let Some(key) = exa_key {
        engines.push((
            "Exa",
            Box::pin(async move { with_retry(|| search_exa(query, num, key)).await }),
        ));
    }
    engines.push((
        "Brave",
        Box::pin(async move { with_retry(|| search_brave(query, num)).await }),
    ));
    engines.push((
        "DuckDuckGo",
        Box::pin(async move { with_retry(|| search_duckduckgo(query, num)).await }),
    ));
    engines.push((
        "Startpage",
        Box::pin(async move { with_retry(|| search_startpage(query, num)).await }),
    ));
    engines
}

#[derive(Debug, Default)]
struct EngineOutcome {
    results: Option<(Vec<SearchResult>, &'static str)>,
    failures: Vec<EngineFailure>,
}

/// 按固定顺序逐台尝试，第一台给出非空结果即停；全落空时保留每台的失败原因。
async fn run_engines(engines: Vec<(&'static str, EngineFuture<'_>)>) -> EngineOutcome {
    let mut outcome = EngineOutcome::default();
    for (name, engine) in engines {
        match timeout(ENGINE_BUDGET, engine).await {
            Ok(Ok(results)) if !results.is_empty() => {
                outcome.results = Some((results, name));
                return outcome;
            }
            Ok(Ok(_)) => outcome
                .failures
                .push(EngineFailure::new(name, FailureKind::Empty, "")),
            Ok(Err(failure)) => outcome.failures.push(failure),
            Err(_) => {
                log(format!("{name} exceeded its engine budget"));
                outcome.failures.push(EngineFailure::new(
                    name,
                    FailureKind::Timeout,
                    "engine budget exceeded",
                ));
            }
        }
    }
    outcome
}

#[derive(Debug)]
enum SearchOutcome {
    Results {
        results: Vec<SearchResult>,
        source: &'static str,
    },
    Failures(Vec<EngineFailure>),
    Cancelled,
    BudgetExceeded,
}

async fn cancelled(signal: Option<&CancellationToken>) {
    match signal {
        Some(token) => token.cancelled().await,
        None => std::future::pending::<()>().await,
    }
}

/// 取消优先于结果：整体预算与取消信号共用一个 select。
async fn await_outcome(
    work: impl Future<Output = EngineOutcome>,
    signal: Option<&CancellationToken>,
) -> SearchOutcome {
    tokio::select! {
        biased;
        _ = cancelled(signal) => SearchOutcome::Cancelled,
        result = timeout(SEARCH_BUDGET, work) => match result {
            Ok(EngineOutcome { results: Some((results, source)), .. }) => {
                SearchOutcome::Results { results, source }
            }
            Ok(EngineOutcome { results: None, failures }) => SearchOutcome::Failures(failures),
            Err(_) => SearchOutcome::BudgetExceeded,
        },
    }
}

async fn run_search(query: &str, num: u32, signal: Option<&CancellationToken>) -> SearchOutcome {
    let key = exa_api_key();
    let work = run_engines(engine_plan(query, num, key.as_deref()));
    await_outcome(work, signal).await
}

fn offline_result() -> CoreToolResult {
    CoreToolResult {
        llm_content: None,
        return_display: None,
        output: "Web search is unavailable because offline mode is ON. Do not retry — it stays \
                 off until the user turns offline mode off."
            .to_string(),
        error: None,
        data: None,
    }
}

fn cancelled_result() -> CoreToolResult {
    CoreToolResult {
        llm_content: None,
        return_display: None,
        output: "Web search was cancelled before it finished, so no results were collected. \
                 Nothing is wrong with the query; run the search again only if you still need it."
            .to_string(),
        error: None,
        data: None,
    }
}

fn budget_result(query: &str) -> CoreToolResult {
    CoreToolResult {
        llm_content: None,
        return_display: None,
        output: format!(
            "Web search for \"{query}\" exceeded its {}-second budget before any backend \
             answered. This is a connectivity or blocking problem, not an empty result set: \
             do not conclude that nothing exists. Report that the search could not complete.",
            SEARCH_BUDGET.as_secs()
        ),
        error: None,
        data: None,
    }
}

/// 全落空时的结论：网络不通 / 被反爬 / 真实零结果，三者给模型的建议不同。
fn no_results_result(query: &str, failures: &[EngineFailure]) -> CoreToolResult {
    let network_down = !failures.is_empty() && failures.iter().all(|f| f.kind.is_network());
    let blocked = failures.iter().any(|f| f.kind.is_blocked());

    let hint = if network_down {
        "Every search backend failed to connect or timed out, so this network cannot reach \
         them (no proxy configured, or they are blocked). Do not retry the same search: it \
         will fail identically. Tell the user to check connectivity or configure a proxy."
    } else if blocked {
        "The search backends rejected automated access (anti-bot challenge, rate limit, or \
         rejected credentials). This says nothing about whether the answer exists. Do not \
         repeat the identical query right away; wait, rephrase, or ask the user to configure \
         a search API key (EXA_API_KEY)."
    } else {
        "The backends answered but returned no usable results, which usually means the query \
         is too narrow or the result markup changed. Rephrase with different keywords before \
         trying again."
    };

    let detail = if failures.is_empty() {
        String::new()
    } else {
        format!(
            "\n\nBackend status:\n{}",
            failures
                .iter()
                .map(EngineFailure::describe)
                .collect::<Vec<_>>()
                .join("\n")
        )
    };

    log(format!("no results for '{query}': {failures:?}"));

    CoreToolResult {
        llm_content: None,
        return_display: None,
        output: format!("No results for \"{query}\". {hint}{detail}"),
        error: None,
        data: None,
    }
}

/// 内联正文：与搜索共享取消信号，且有独立预算；失败只影响这一条结果。
async fn inline_page(url: &str, signal: Option<&CancellationToken>) -> Option<String> {
    tokio::select! {
        biased;
        _ = cancelled(signal) => None,
        page = timeout(INLINE_PAGE_BUDGET, fetch_page(url)) => match page {
            Ok(Ok(page)) => {
                let text = page.text.trim();
                if text.is_empty() {
                    None
                } else {
                    Some(truncate_chars(text, CONTENT_EXCERPT_CHARS))
                }
            }
            Ok(Err(error)) => {
                log(format!("inline extraction failed for {url}: {}", error.error_type));
                None
            }
            Err(_) => {
                log(format!("inline extraction timed out for {url}"));
                None
            }
        },
    }
}

async fn format_results(
    query: &str,
    results: &[SearchResult],
    source: &str,
    inline_pages: usize,
    signal: Option<&CancellationToken>,
) -> String {
    let mut output = format!(
        "Found {} result(s) for \"{}\" via {}.\n\n",
        results.len(),
        query,
        source
    );

    for (index, result) in results.iter().enumerate() {
        let snippet = if result.snippet.is_empty() {
            "(no snippet)"
        } else {
            result.snippet.as_str()
        };
        output.push_str(&format!(
            "{}. {}\n   URL: {}\n   Snippet: {}\n",
            index + 1,
            result.title,
            result.url,
            snippet
        ));
        if index < inline_pages {
            match inline_page(&result.url, signal).await {
                Some(text) => output.push_str(&format!("   Content excerpt: {text}\n")),
                None => output.push_str("   (Content extraction failed)\n"),
            }
        }
        output.push('\n');
    }

    if inline_pages == 0 {
        output.push_str(
            "These are titles, URLs and snippets only. Call WebFetch on one of the URLs above \
             when you need a page's full text. Results come from a live search, so a repeated \
             query may return a different set — rephrase instead of repeating it.\n",
        );
    }
    output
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
        signal: Option<&CancellationToken>,
        update_output: Option<std::sync::Arc<dyn Fn(String) + Send + Sync>>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<CoreToolResult, Box<dyn std::error::Error>>>
                + Send
                + '_,
        >,
    > {
        let query = self.params.query.clone();
        let num = self.params.num.unwrap_or(5).clamp(1, MAX_RESULTS);
        // CancellationToken 内部是 Arc，clone 代价极低；放进 async block 才能在返回的
        // future 里 await 它（trait 签名把 signal 的生命周期挡在了外面）。
        let signal = signal.cloned();

        Box::pin(async move {
            if crate::core::offline::is_offline() {
                log("refusing search (offline mode)");
                return Ok(offline_result());
            }

            log(format!("starting search: query='{query}', num={num}"));
            let progress = |message: String| {
                log(&message);
                if let Some(callback) = update_output.as_ref() {
                    callback(message);
                }
            };
            progress(format!("Searching the web: {query}"));

            let outcome = run_search(&query, num, signal.as_ref()).await;
            let (results, source) = match outcome {
                SearchOutcome::Results { results, source } => (results, source),
                SearchOutcome::Failures(failures) => {
                    return Ok(no_results_result(&query, &failures))
                }
                SearchOutcome::Cancelled => return Ok(cancelled_result()),
                SearchOutcome::BudgetExceeded => return Ok(budget_result(&query)),
            };

            progress(format!(
                "Used {source} to return {} result(s)",
                results.len()
            ));

            let inline_pages = inline_content_pages();
            let output =
                format_results(&query, &results, source, inline_pages, signal.as_ref()).await;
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

impl BaseDeclarativeTool for WebSearchTool {
    fn name(&self) -> &str {
        "WebSearch"
    }

    fn display_name(&self) -> &str {
        "Web Search"
    }

    fn description(&self) -> &str {
        "Search the web and return titles, URLs and snippets. Uses the Exa search API when \
         EXA_API_KEY is set, otherwise Brave, then DuckDuckGo, then Startpage. Page bodies are \
         not included; call WebFetch for those."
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
        let params: WebSearchParams = serde_json::from_value(params)?;
        Ok(Box::new(WebSearchInvocation { params }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(title: &str, url: &str) -> SearchResult {
        SearchResult {
            title: title.to_string(),
            url: url.to_string(),
            snippet: String::new(),
        }
    }

    type FakeEngine =
        Pin<Box<dyn Future<Output = Result<Vec<SearchResult>, EngineFailure>> + Send>>;

    fn fake_engine(
        name: &'static str,
        outcome: Result<Vec<SearchResult>, EngineFailure>,
    ) -> (&'static str, FakeEngine) {
        (name, Box::pin(async move { outcome }))
    }

    #[test]
    fn brave_fixture_keeps_only_external_results() {
        let html = r#"
            <html><body>
              <article data-testid="result">
                <div data-testid="result-title"><a href="/search?q=more">Internal</a></div>
                <div data-testid="result-excerpt">internal link</div>
              </article>
              <article data-testid="result">
                <div data-testid="result-title"><a href="https://example.com/a">First</a></div>
                <div data-testid="result-excerpt">  first   snippet </div>
              </article>
              <article data-testid="result">
                <div data-testid="result-title"><a href="https://example.com/b">Second</a></div>
                <div data-testid="result-excerpt">second snippet</div>
              </article>
            </body></html>"#;
        let results = parse_brave(html, 5);
        assert_eq!(results.len(), 2, "{results:?}");
        assert_eq!(results[0].url, "https://example.com/a");
        assert_eq!(results[0].snippet, "first snippet");
        assert!(results.iter().all(|r| !r.url.contains("search.brave.com")));
    }

    #[test]
    fn filtering_happens_before_truncation() {
        // 前两个容器无效时，后面的有效结果仍要补足请求的条数。
        let html = r#"
            <html><body>
              <article data-testid="result"><div data-testid="result-title">No link</div></article>
              <article data-testid="result">
                <div data-testid="result-title"><a href="/ask?q=x">Internal</a></div>
              </article>
              <article data-testid="result">
                <div data-testid="result-title"><a href="https://example.com/1">One</a></div>
              </article>
              <article data-testid="result">
                <div data-testid="result-title"><a href="https://example.com/2">Two</a></div>
              </article>
            </body></html>"#;
        let results = parse_brave(html, 2);
        assert_eq!(results.len(), 2, "{results:?}");
        assert_eq!(results[1].url, "https://example.com/2");
    }

    #[test]
    fn duplicate_urls_are_dropped() {
        let candidates = vec![
            result("A", "https://example.com/a"),
            result("A again", "https://example.com/a"),
            result("B", "https://example.com/b"),
        ];
        let results = finalize_results(candidates, 5);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].title, "A");
    }

    #[test]
    fn url_normalization_rejects_credentials_and_engine_hosts() {
        assert_eq!(
            normalize_result_url("//example.com/x#frag", "search.brave.com").as_deref(),
            Some("https://example.com/x")
        );
        assert!(normalize_result_url("/search?q=x", "search.brave.com").is_none());
        assert!(normalize_result_url("javascript:alert(1)", "search.brave.com").is_none());
        assert!(
            normalize_result_url("https://user:pass@example.com/", "search.brave.com").is_none()
        );
        assert!(normalize_result_url("https://search.brave.com/x", "search.brave.com").is_none());
        assert!(
            normalize_result_url("https://safe.search.brave.com/x", "search.brave.com").is_none()
        );
    }

    #[test]
    fn ddg_redirect_is_unwrapped_with_single_utf8_decode() {
        let raw = "//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2F%E4%B8%AD%E6%96%87%3Fa%3D1&rut=abc";
        assert_eq!(
            unwrap_ddg_redirect(raw).as_deref(),
            Some("https://example.com/中文?a=1")
        );
        // 只解码一次：结果里的 %20 必须保留，不能被二次解码成空格。
        let raw = "https://duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fa%2520b";
        assert_eq!(
            unwrap_ddg_redirect(raw).as_deref(),
            Some("https://example.com/a%20b")
        );
        assert!(unwrap_ddg_redirect("https://example.com/plain").is_none());
    }

    #[test]
    fn duckduckgo_fixture_unwraps_redirects_and_filters_ads() {
        let html = r#"
            <html><body>
              <div class="result result--ad">
                <a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fads.example%2F">Ad</a>
                <a class="result__snippet">sponsored</a>
              </div>
              <div class="result">
                <a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fdoc">Doc</a>
                <a class="result__snippet">useful   snippet</a>
              </div>
            </body></html>"#;
        let results = parse_duckduckgo(html, 5);
        assert_eq!(results.len(), 2, "{results:?}");
        assert_eq!(results[1].url, "https://example.com/doc");
        assert_eq!(results[1].snippet, "useful snippet");
    }

    #[test]
    fn startpage_fixture_uses_title_link_and_description() {
        let html = r#"
            <html><body>
              <div class="w-gl__result">
                <div class="w-gl__title"><a href="https://example.com/sp">Startpage hit</a></div>
                <p class="w-gl__description">sp description</p>
              </div>
              <div class="w-gl__result">
                <div class="w-gl__title"><a href="https://www.startpage.com/do/search?q=x">internal</a></div>
              </div>
            </body></html>"#;
        let results = parse_startpage(html, 5);
        assert_eq!(results.len(), 1, "{results:?}");
        assert_eq!(results[0].url, "https://example.com/sp");
        assert_eq!(results[0].snippet, "sp description");
    }

    #[test]
    fn challenge_pages_are_not_reported_as_empty_results() {
        let html = "<html><body><p>Please verify you are human to continue.</p></body></html>";
        assert!(looks_like_challenge(html));
        let failure = engine_outcome("Brave", html, Vec::new()).unwrap_err();
        assert_eq!(failure.kind, FailureKind::Blocked);

        let normal = "<html><body><p>ordinary page about captcha-free forms</p></body></html>";
        assert!(
            engine_outcome("Brave", normal, vec![result("A", "https://example.com/a")]).is_ok()
        );
    }

    #[tokio::test]
    async fn engines_are_tried_in_fixed_order_until_one_answers() {
        let engines = vec![
            fake_engine(
                "Exa",
                Err(EngineFailure::new("Exa", FailureKind::Auth, "HTTP 401")),
            ),
            fake_engine(
                "Brave",
                Err(EngineFailure::new("Brave", FailureKind::Blocked, "")),
            ),
            fake_engine(
                "DuckDuckGo",
                Ok(vec![result("hit", "https://example.com/hit")]),
            ),
            fake_engine(
                "Startpage",
                Ok(vec![result("unused", "https://example.com/other")]),
            ),
        ];

        let outcome = run_engines(engines).await;
        let (results, source) = outcome.results.expect("second engine should win");
        assert_eq!(source, "DuckDuckGo");
        assert_eq!(results.len(), 1);
        assert_eq!(outcome.failures.len(), 2, "earlier failures are kept");
    }

    #[tokio::test]
    async fn empty_engine_results_are_recorded_as_empty_not_success() {
        let engines = vec![fake_engine("Brave", Ok(Vec::new()))];
        let outcome = run_engines(engines).await;
        assert!(outcome.results.is_none());
        assert_eq!(outcome.failures.len(), 1);
        assert_eq!(outcome.failures[0].kind, FailureKind::Empty);
    }

    #[tokio::test]
    async fn retry_happens_once_for_transient_failures_only() {
        use std::cell::Cell;

        let attempts = Cell::new(0);
        let outcome = with_retry(|| {
            attempts.set(attempts.get() + 1);
            async {
                if attempts.get() == 1 {
                    Err(EngineFailure::new("Brave", FailureKind::RateLimited, ""))
                } else {
                    Ok(vec![result("ok", "https://example.com/ok")])
                }
            }
        })
        .await;
        assert!(outcome.is_ok());
        assert_eq!(attempts.get(), 2);

        let attempts = Cell::new(0);
        let outcome = with_retry(|| {
            attempts.set(attempts.get() + 1);
            async {
                Err::<Vec<SearchResult>, _>(EngineFailure::new("Brave", FailureKind::Blocked, ""))
            }
        })
        .await;
        assert!(outcome.is_err());
        assert_eq!(attempts.get(), 1, "anti-bot must not be retried");
    }

    #[tokio::test]
    async fn cancellation_wins_over_pending_backends() {
        let token = CancellationToken::new();
        token.cancel();
        let outcome = await_outcome(
            run_engines(vec![fake_engine(
                "Brave",
                Ok(vec![result("a", "https://example.com/a")]),
            )]),
            Some(&token),
        )
        .await;
        assert!(matches!(outcome, SearchOutcome::Cancelled));

        let token = CancellationToken::new();
        let cancel = token.clone();
        let pending = tokio::spawn(async move {
            await_outcome(
                run_engines(vec![(
                    "Brave",
                    Box::pin(std::future::pending::<
                        Result<Vec<SearchResult>, EngineFailure>,
                    >()) as FakeEngine,
                )]),
                Some(&cancel),
            )
            .await
        });
        tokio::task::yield_now().await;
        token.cancel();
        let outcome = tokio::time::timeout(Duration::from_secs(5), pending)
            .await
            .expect("cancellation must not hang")
            .expect("task must not panic");
        assert!(matches!(outcome, SearchOutcome::Cancelled));
    }

    #[test]
    fn failure_classification_drives_the_hint() {
        let network = vec![
            EngineFailure::new("Brave", FailureKind::Timeout, ""),
            EngineFailure::new("DuckDuckGo", FailureKind::Network, ""),
        ];
        let network_out = no_results_result("q", &network).output;
        assert!(network_out.contains("failed to connect"), "{network_out}");
        assert!(network_out.contains("Brave: timed out"), "{network_out}");

        let blocked = vec![
            EngineFailure::new("Brave", FailureKind::Blocked, "challenge page"),
            EngineFailure::new("DuckDuckGo", FailureKind::Empty, ""),
        ];
        let blocked_out = no_results_result("q", &blocked).output;
        assert!(
            blocked_out.contains("rejected automated access"),
            "{blocked_out}"
        );
        assert!(!blocked_out.contains("failed to connect"), "{blocked_out}");

        let empty = vec![EngineFailure::new("Brave", FailureKind::Empty, "")];
        let empty_out = no_results_result("q", &empty).output;
        assert!(empty_out.contains("too narrow"), "{empty_out}");

        let cancelled = cancelled_result().output;
        assert!(cancelled.contains("cancelled"), "{cancelled}");
        assert!(!cancelled.contains("too narrow"), "{cancelled}");
    }

    #[test]
    fn exa_request_asks_for_highlights_and_bounds_results() {
        let body = build_exa_request("rust tokio", 5);
        assert_eq!(body["query"], "rust tokio");
        assert_eq!(body["numResults"], 5);
        assert_eq!(
            body["contents"]["highlights"],
            serde_json::Value::Bool(true)
        );
    }

    #[test]
    fn exa_response_uses_highlights_then_text() {
        let body = r#"{"results":[
            {"title":"Doc","url":"https://example.com/doc","highlights":["first","second"]},
            {"title":"","url":"https://example.com/plain","text":"body   text"},
            {"title":"Bad","url":"https://exa.ai/internal"}
        ]}"#;
        let results = parse_exa_response(body, 5).expect("valid json");
        assert_eq!(results.len(), 2, "{results:?}");
        assert_eq!(results[0].snippet, "first second");
        assert_eq!(results[1].title, "example.com");
        assert_eq!(results[1].snippet, "body text");
        assert!(parse_exa_response("not json", 5).is_err());
    }

    #[tokio::test]
    async fn result_output_does_not_promise_identical_repeats() {
        let output = format_results(
            "q",
            &[result("Title", "https://example.com/a")],
            "Brave",
            0,
            None,
        )
        .await;
        assert!(output.contains("via Brave"));
        assert!(output.contains("may return a different set"), "{output}");
        assert!(!output.contains("same list"), "{output}");
        assert!(output.contains("(no snippet)"));
    }

    #[test]
    fn snippet_and_title_are_bounded() {
        let long = "词".repeat(MAX_SNIPPET_CHARS * 3);
        let results = finalize_results(
            vec![SearchResult {
                title: "  spaced   title  ".to_string(),
                url: "https://example.com/a".to_string(),
                snippet: long,
            }],
            5,
        );
        assert_eq!(results[0].title, "spaced title");
        assert!(results[0].snippet.chars().count() <= MAX_SNIPPET_CHARS + 3);
    }
}
