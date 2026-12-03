//! Provider 协议层错误解析。
//!
//! provider 的失败响应里有三层可用信息，从可靠到不可靠依次是：
//!
//! 1. **HTTP 状态码** —— 协议层最粗但最稳的信号（429 / 401 / 529 …）。
//! 2. **响应体里的机器可读码** —— OpenAI 的 `error.code`
//!    （`context_length_exceeded` / `insufficient_quota`）、Anthropic 的
//!    `error.type`（`rate_limit_error` / `overloaded_error`）、Gemini 的
//!    `error.status`（`RESOURCE_EXHAUSTED` / `INVALID_ARGUMENT`）。
//!    这些码是**协议的一部分**，provider 改文案不会改它们。
//! 3. **错误文案** —— 各家自由发挥，只能兜底。
//!
//! 之前散落各处的 `content.contains("prompt_too_long")` 之类判断全部落在
//! 第 3 层：既漏掉没带这几个词的等价错误，又在文案改写后失效。这里把第 2 层
//! 抽出来，做成一张**协议码表** —— 判断依据变成"这个 provider 说了什么码"，
//! 而不是"这段文字里有没有某个词"。
//!
//! 用法：[`ProtocolError::parse`] 抽出结构化错误，再交给
//! [`crate::llm::error_kind::LlmErrorKind::classify`] 统一分类。

use serde_json::Value;

/// provider 协议里出现过的机器可读错误码（已归一化）。
///
/// 只保留**处置方式不同**的码 —— 同一处置方式的多个厂商写法折叠成一个
/// 变体，避免上层出现 `OpenAIContextLength | AnthropicContextLength`
/// 这种只差名字的分支。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProtocolErrorCode {
    /// 上下文/输入超限 —— 要压缩上下文，不是重试。
    ContextLengthExceeded,
    /// 请求里的**输出**上限超过模型允许值 —— 要调小请求上限。
    OutputLimitExceeded,
    /// 限流 —— 退避或换 provider 后重试有效。
    RateLimitExceeded,
    /// 配额/余额耗尽 —— 重试无效。
    InsufficientQuota,
    /// 鉴权失败 —— 重试无效。
    AuthenticationFailed,
    /// 权限不足 —— 重试无效。
    PermissionDenied,
    /// 上游过载 —— 退避后重试有效。
    Overloaded,
    /// 上游服务不可用 —— 退避后重试有效。
    ServiceUnavailable,
    /// 上游内部错误 —— 退避后重试可能有效。
    ServerError,
    /// 请求本身非法（参数、工具 schema）。
    InvalidRequest,
    /// 媒体文件过大（图片/PDF 超过接口限制）。
    MediaTooLarge,
}

/// 一张协议码表：厂商原始写法 → 归一化后的协议码。
///
/// 键是小写下划线形式。**这张表是"按协议请求码判断"的唯一出处** ——
/// 上层不再各自 `contains("...")`。
fn lookup(raw: &str) -> Option<ProtocolErrorCode> {
    let key = raw.trim().to_ascii_lowercase().replace(['-', ' '], "_");
    Some(match key.as_str() {
        // ── 上下文超限 ──
        "context_length_exceeded"
        | "context_window_exceeded"
        | "prompt_too_long"
        | "input_too_long"
        | "too_many_tokens"
        | "context_length" => ProtocolErrorCode::ContextLengthExceeded,
        // ── 输出上限越界 ──
        "max_output_tokens"
        | "output_limit_exceeded"
        | "max_tokens_exceeded"
        | "output_token_limit" => ProtocolErrorCode::OutputLimitExceeded,
        // ── 限流 ──
        "rate_limit_exceeded" | "rate_limit_error" | "too_many_requests" | "resource_exhausted" => {
            ProtocolErrorCode::RateLimitExceeded
        }
        // ── 配额 ──
        "insufficient_quota"
        | "quota_exceeded"
        | "billing_error"
        | "billing_hard_limit_reached" => ProtocolErrorCode::InsufficientQuota,
        // ── 鉴权 / 权限 ──
        "invalid_api_key" | "authentication_error" | "unauthenticated" | "invalid_token" => {
            ProtocolErrorCode::AuthenticationFailed
        }
        "permission_denied" | "permission_error" => ProtocolErrorCode::PermissionDenied,
        // ── 过载 / 服务不可用 / 内部错误 ──
        "overloaded_error" | "overloaded" => ProtocolErrorCode::Overloaded,
        "service_unavailable" | "unavailable" => ProtocolErrorCode::ServiceUnavailable,
        "internal_error" | "internal_server_error" => ProtocolErrorCode::ServerError,
        // ── 请求非法 ──
        // 注意：Anthropic 用 `invalid_request_error` 同时表示"上下文超限"和
        // "参数非法"，只有文案能区分 —— 所以这个码不能单独定级，见
        // `LlmErrorKind::decisive_kind`。
        "invalid_request_error" | "invalid_argument" => ProtocolErrorCode::InvalidRequest,
        // ── 媒体过大 ──
        "image_too_large"
        | "file_too_large"
        | "pdf_too_large"
        | "media_size"
        | "image_size_exceeded"
        | "file_size_exceeded" => ProtocolErrorCode::MediaTooLarge,
        _ => return None,
    })
}

/// HTTP 状态码 → 协议码。
///
/// 状态码是协议层**最稳**的信号：provider 可以改写文案和机器码，但
/// 401/402/429/5xx 的语义不会变。[`ProtocolError::parse`] 在机器码识别不出来
/// 时用它兜底，[`detect_code_from_text`] 用它识别裸文本里的状态码。
///
/// 只收**处置方式不同**的码 —— 529 是 Anthropic 私有的过载码，也折叠进来。
pub fn protocol_code_from_status(status: u16) -> Option<ProtocolErrorCode> {
    Some(match status {
        402 => ProtocolErrorCode::InsufficientQuota,
        401 | 403 => ProtocolErrorCode::AuthenticationFailed,
        429 => ProtocolErrorCode::RateLimitExceeded,
        529 => ProtocolErrorCode::Overloaded,
        500 | 502 | 503 | 504 => ProtocolErrorCode::ServerError,
        400 | 422 => ProtocolErrorCode::InvalidRequest,
        _ => return None,
    })
}

/// 从 provider 的错误响应体里解析出的结构化错误。
///
/// 字段都允许缺失 —— 不同厂商给的形状不一样（OpenAI 给 `error.code`，
/// Anthropic 给 `error.type`，Gemini 给 `error.status` 且 `code` 是数字）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProtocolError {
    /// HTTP 状态码（若响应里带）。
    pub status: Option<u16>,
    /// 归一化后的协议码（若能识别）。
    pub code: Option<ProtocolErrorCode>,
    /// provider 返回的原始 code 字符串（未归一化），用于日志。
    pub raw_code: Option<String>,
    /// provider 返回的 message（剥掉本地壳后的服务器文案）。
    pub message: Option<String>,
}

impl ProtocolError {
    /// 从错误文本里解析协议层信息。
    ///
    /// 错误文本通常是几层壳叠着的：
    /// `Provider error: rig openai stream error: ProviderResponseError: {json}`。
    /// 所以做法是：找出第一个能解析成 JSON 的 `{...}` 片段，再从里面取
    /// `error.code` / `error.type` / `error.status`。
    ///
    /// 解析不出来就返回 `None` —— 调用方退回文案启发式。
    pub fn parse(error: &str) -> Option<Self> {
        let json = extract_json_object(error)?;
        let value: Value = serde_json::from_str(&json).ok()?;

        // 错误对象可能在顶层，也可能在 `error` 下（OpenAI/Anthropic 惯例）。
        let err = value.get("error").unwrap_or(&value);

        let raw_code = err
            .get("code")
            .and_then(|v| v.as_str())
            .or_else(|| err.get("type").and_then(|v| v.as_str()))
            .or_else(|| err.get("status").and_then(|v| v.as_str()))
            .map(str::to_string);

        // Gemini 的 `error.code` 是数字状态码，不是字符串码。
        let status = err
            .get("code")
            .and_then(|v| v.as_u64())
            .and_then(|n| u16::try_from(n).ok())
            .or_else(|| {
                err.get("status")
                    .and_then(|v| v.as_u64())
                    .and_then(|n| u16::try_from(n).ok())
            })
            .or_else(|| {
                value
                    .get("status")
                    .and_then(|v| v.as_u64())
                    .and_then(|n| u16::try_from(n).ok())
            });

        let message = err
            .get("message")
            .and_then(|v| v.as_str())
            .or_else(|| value.get("message").and_then(|v| v.as_str()))
            .map(str::to_string);

        // 机器码优先；识别不出来时用 HTTP 状态码兜底 —— 两者都是协议层的
        // 稳定信号，比文案启发式可靠。
        let code = raw_code
            .as_deref()
            .and_then(lookup)
            .or_else(|| status.and_then(protocol_code_from_status));

        Some(Self {
            status,
            code,
            raw_code,
            message,
        })
    }
}

/// 找出错误文本里第一个能解析成 JSON 的对象片段。
///
/// 从每个 `{` 起做括号配对（跳过字符串字面量），截出完整 JSON 再解析，
/// 第一个解析成功的胜出 —— 壳前缀里不会有 `{`，通常第一个就命中。
fn extract_json_object(error: &str) -> Option<String> {
    for (start, ch) in error.char_indices() {
        if ch != '{' {
            continue;
        }
        let Some(end) = matching_brace(error, start) else {
            continue;
        };
        let candidate = &error[start..=end];
        if serde_json::from_str::<Value>(candidate).is_ok() {
            return Some(candidate.to_string());
        }
    }
    None
}

/// 从 `start`（必须指向 `{`）做括号配对，返回配对 `}` 的字节下标。
/// 字符串字面量内的括号与转义引号不计入。
pub(crate) fn matching_brace(s: &str, start: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    debug_assert_eq!(bytes[start], b'{');
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate().skip(start) {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

// ─────────────────────────── 文案层的协议标记 ───────────────────────────
//
// 下面这组标记不是"随便挑的关键词"，而是协议里出现过的**参数名 / 错误名**：
// OpenAI 的 `max_tokens`、Gemini 的 `output token count`、各家的
// `maximum number of tokens allowed`。集中放在这里，是为了让上层只保留
// 一处"哪些词代表协议概念"的知识。

/// 请求里"输出 token 上限"这个参数的各家写法。
const OUTPUT_LIMIT_MARKERS: &[&str] = &[
    "max_tokens",
    "maxoutputtokens",
    "max output tokens",
    "max_output_tokens",
    "output token limit",
    "output token count",
];

/// 文案里表达了"越界 / 超过允许值"的信号。
const OUTPUT_OVERFLOW_MARKERS: &[&str] = &[
    "too large",
    "exceeds",
    "exceeded",
    "greater than",
    "maximum number of tokens allowed",
    "must be less than",
    "invalid value",
    "cannot be exceeded",
];

/// 文案里点名了"输出 token 上限"这个参数（不管有没有说它越界）。
///
/// 用来回答"这条错误是不是在谈输出上限" —— 例如 provider 明确说
/// `max_tokens is too large: 32000`。
pub fn mentions_output_token_limit(text: &str) -> bool {
    let lower = text.to_lowercase();
    OUTPUT_LIMIT_MARKERS.iter().any(|m| lower.contains(m))
}

/// 文案里既点名了"输出 token 上限"，又表达了"它越界了"。
///
/// 两个信号必须同时出现 —— 只看其中一个会误判：
///
/// - OpenAI 输入超限：`This model's maximum context length is 8192 tokens.
///   However, you requested 20000 tokens (19000 in the messages, 1000 in the
///   completion).` —— 有 "maximum"，但没点名 `max_tokens`，不该判成输出越界。
/// - Gemini 输入超限：`The input token count (250000) exceeds the maximum
///   number of tokens allowed (200000).` —— 有 "exceeds"，但说的是 **input**
///   token count，不是输出上限。
///
/// 反过来，Anthropic 的输出越界文案
/// `max_tokens: 250000 > 64000, which is the maximum number of tokens allowed
/// for this model` 两个信号都有 ✓。
pub fn mentions_output_token_overflow(text: &str) -> bool {
    if !mentions_output_token_limit(text) {
        return false;
    }
    let lower = text.to_lowercase();
    OUTPUT_OVERFLOW_MARKERS.iter().any(|m| lower.contains(m))
}

/// 媒体（图片/PDF）超过接口限制的文案标记。
///
/// 同样来自协议：OpenAI 的 `image_too_large`、Anthropic 的
/// `file_too_large`、Gemini 的 `media_size`，以及各家把码写进 message 的
/// 变体。
const MEDIA_TOO_LARGE_MARKERS: &[&str] = &[
    "image_too_large",
    "file_too_large",
    "pdf_too_large",
    "media_size",
    "image_size_exceeded",
    "file_size_exceeded",
    "image_size",
    "pdf_size",
    "maximum_image_size",
    "maximum_pdf_size",
    "image is too large",
    "file too large",
    "exceeds the maximum size",
];

/// 文案里是否在说"媒体文件超过接口限制"。
///
/// 协议码表覆盖不到的情况（provider 把码直接写进 message）由这里兜底。
pub fn is_media_too_large(text: &str) -> bool {
    let lower = text.to_lowercase();
    MEDIA_TOO_LARGE_MARKERS.iter().any(|m| lower.contains(m))
}

/// 文案里是否**点名了某个协议码**。
///
/// 这是 `lookup`（机器码）的文案版本：把"这个词在错误文案里出现"翻译成
/// 同一个 [`ProtocolErrorCode`]，避免上层再写一遍 `contains("prompt_too_long")`。
/// 一家 provider 改了文案写法时，只改这张表。
const TEXT_CODE_MARKERS: &[(&[&str], ProtocolErrorCode)] = &[
    // 终止类在前：OpenAI 用 429 承载欠费，配额文案必须能压过限流码。
    (
        &[
            "payment required",
            "insufficient balance",
            "insufficient_quota",
            "insufficient quota",
            "exceeded your current quota",
            "arrearage",
            "billing",
            "credit balance",
            "out of credit",
        ],
        ProtocolErrorCode::InsufficientQuota,
    ),
    (
        &[
            "unauthorized",
            "incorrect api key",
            "invalid api key",
            "invalid_api_key",
            "authentication",
            "permission denied",
        ],
        ProtocolErrorCode::AuthenticationFailed,
    ),
    // 输出上限越界在上下文超限之前：两者共用 context_length_exceeded。
    (&[], ProtocolErrorCode::OutputLimitExceeded),
    (
        &["rate limit", "rate_limit", "too many requests"],
        ProtocolErrorCode::RateLimitExceeded,
    ),
    (&["overloaded", "capacity"], ProtocolErrorCode::Overloaded),
    (
        &[
            "context window exceeds",
            "context_length_exceeded",
            "context length",
            "maximum context",
            "too many tokens",
            "prompt is too long",
            "prompt_too_long",
        ],
        ProtocolErrorCode::ContextLengthExceeded,
    ),
    (
        &[
            "internal server error",
            "bad gateway",
            "service unavailable",
            "gateway timeout",
        ],
        ProtocolErrorCode::ServerError,
    ),
    (
        &["invalid_request", "bad request"],
        ProtocolErrorCode::InvalidRequest,
    ),
];

/// 从自由文本里识别协议码。
///
/// 只覆盖协议层概念（配额 / 鉴权 / 限流 / 超限 / 5xx / 非法请求 / HTTP 状态码）；
/// 网络超时、DNS 失败等本地链路错误不属于协议，留在 `LlmErrorKind` 里判。
pub fn detect_code_from_text(text: &str) -> Option<ProtocolErrorCode> {
    let lower = text.to_lowercase();
    for (markers, code) in TEXT_CODE_MARKERS {
        // 输出上限越界是"点名了参数 + 表达了越界"的双信号，单独判。
        if *code == ProtocolErrorCode::OutputLimitExceeded {
            if mentions_output_token_overflow(&lower) {
                return Some(*code);
            }
            continue;
        }
        if markers.iter().any(|marker| lower.contains(marker)) {
            return Some(*code);
        }
    }

    // 文案没点名协议码时，再找作为独立 token 出现的 HTTP 状态码。
    // 必须卡边界：毫秒数 / token 数 / 端口号里常嵌着 401、403、500。
    for status in [402, 401, 403, 429, 529, 500, 502, 503, 504, 400, 422] {
        if mentions_status_code(&lower, status) {
            return protocol_code_from_status(status);
        }
    }
    None
}

/// 错误文本里是否**作为一个独立的 token** 出现了某个 HTTP 状态码。
///
/// # 为什么要卡边界
///
/// 直接 `contains("401")` 会把 `"operation timed out after 40130ms"`、
/// `"prompt is too long: 250403 tokens"` 这类文本误判成 Auth —— 而 Auth 是
/// 终止类，会把网络超时渲染成"The API key was rejected"。判定规则：出现的
/// 前后都不能是字母或数字；JSON 里的 `"code":"403"` 两侧是引号，仍算命中。
pub fn mentions_status_code(error: &str, code: u16) -> bool {
    let lower = error.to_lowercase();
    let needle = code.to_string();
    let bytes = lower.as_bytes();
    let mut search_from = 0usize;

    while let Some(rel) = lower[search_from..].find(&needle) {
        let start = search_from + rel;
        let end = start + needle.len();
        let before_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let after_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
        // 不是独立 token（"40130" 里的 "401"），从下一个字节继续找。
        search_from = start + 1;
        if search_from >= lower.len() {
            break;
        }
    }
    false
}

/// 供 [`crate::llm::error_kind`] 使用的协议码辅助判断。
impl ProtocolErrorCode {
    /// 这个码是否表示"媒体文件过大"。
    pub fn is_media_too_large(self) -> bool {
        matches!(self, Self::MediaTooLarge)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_openai_style_code() {
        let err = r#"Provider error: rig openai stream error: ProviderResponseError: {"error":{"message":"This model's maximum context length is 8192 tokens","type":"invalid_request_error","code":"context_length_exceeded"}}"#;
        let parsed = ProtocolError::parse(err).expect("should parse");
        assert_eq!(parsed.code, Some(ProtocolErrorCode::ContextLengthExceeded));
        assert_eq!(parsed.raw_code.as_deref(), Some("context_length_exceeded"));
        assert!(parsed.message.unwrap().contains("maximum context length"));
    }

    #[test]
    fn parses_anthropic_style_type() {
        let err = r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
        let parsed = ProtocolError::parse(err).expect("should parse");
        assert_eq!(parsed.code, Some(ProtocolErrorCode::Overloaded));
    }

    #[test]
    fn parses_gemini_style_numeric_status() {
        let err = r#"{"error":{"code":429,"message":"Resource exhausted","status":"RESOURCE_EXHAUSTED"}}"#;
        let parsed = ProtocolError::parse(err).expect("should parse");
        assert_eq!(parsed.status, Some(429));
        assert_eq!(parsed.code, Some(ProtocolErrorCode::RateLimitExceeded));
    }

    #[test]
    fn unknown_code_yields_no_protocol_code() {
        let err = r#"{"error":{"code":"some_new_vendor_code","message":"hmm"}}"#;
        let parsed = ProtocolError::parse(err).expect("should parse");
        assert_eq!(parsed.code, None);
        // 原始码仍保留，日志里能看出 provider 说了什么。
        assert_eq!(parsed.raw_code.as_deref(), Some("some_new_vendor_code"));
    }

    #[test]
    fn non_json_error_yields_none() {
        assert!(ProtocolError::parse("operation timed out after 40130ms").is_none());
    }

    #[test]
    fn vendor_spellings_fold_to_one_code() {
        assert_eq!(
            lookup("context_length_exceeded"),
            Some(ProtocolErrorCode::ContextLengthExceeded)
        );
        assert_eq!(
            lookup("CONTEXT-LENGTH-EXCEEDED"),
            Some(ProtocolErrorCode::ContextLengthExceeded)
        );
        assert_eq!(
            lookup("Rate Limit Exceeded"),
            Some(ProtocolErrorCode::RateLimitExceeded)
        );
        assert_eq!(lookup("totally_made_up"), None);
    }

    #[test]
    fn output_overflow_needs_both_signals() {
        // Anthropic：点名了参数 + 说它越界 → 输出上限越界。
        assert!(mentions_output_token_overflow(
            "max_tokens: 250000 > 64000, which is the maximum number of tokens allowed for this model"
        ));
        // OpenAI：同上。
        assert!(mentions_output_token_overflow(
            "max_tokens is too large: 32000. This model's maximum context length is 8192 tokens."
        ));
        // Gemini：说的是 output token count。
        assert!(mentions_output_token_overflow(
            "Output token count (250000) exceeds the maximum number of tokens allowed (65536)."
        ));

        // 反例：输入超限 —— 只有"maximum"，没有点名输出上限参数。
        assert!(!mentions_output_token_overflow(
            "This model's maximum context length is 8192 tokens. However, you requested 20000 tokens (19000 in the messages, 1000 in the completion)."
        ));
        // 反例：Gemini 输入超限 —— 有 exceeds，但说的是 input token count。
        assert!(!mentions_output_token_overflow(
            "The input token count (250000) exceeds the maximum number of tokens allowed (200000)."
        ));
    }

    #[test]
    fn status_codes_map_to_protocol_codes() {
        assert_eq!(
            protocol_code_from_status(402),
            Some(ProtocolErrorCode::InsufficientQuota)
        );
        assert_eq!(
            protocol_code_from_status(401),
            Some(ProtocolErrorCode::AuthenticationFailed)
        );
        assert_eq!(
            protocol_code_from_status(403),
            Some(ProtocolErrorCode::AuthenticationFailed)
        );
        assert_eq!(
            protocol_code_from_status(429),
            Some(ProtocolErrorCode::RateLimitExceeded)
        );
        assert_eq!(
            protocol_code_from_status(529),
            Some(ProtocolErrorCode::Overloaded)
        );
        for status in [500, 502, 503, 504] {
            assert_eq!(
                protocol_code_from_status(status),
                Some(ProtocolErrorCode::ServerError)
            );
        }
        for status in [400, 422] {
            assert_eq!(
                protocol_code_from_status(status),
                Some(ProtocolErrorCode::InvalidRequest)
            );
        }
        assert_eq!(protocol_code_from_status(200), None);
        assert_eq!(protocol_code_from_status(554), None);
    }

    #[test]
    fn parse_falls_back_to_status_when_machine_code_is_unknown() {
        let err = r#"{"error":{"code":"vendor_specific_error","message":"hmm"},"status":402}"#;
        let parsed = ProtocolError::parse(err).expect("should parse");
        assert_eq!(parsed.status, Some(402));
        assert_eq!(parsed.code, Some(ProtocolErrorCode::InsufficientQuota));
        // 原始码仍保留，日志里能看出 provider 说了什么。
        assert_eq!(parsed.raw_code.as_deref(), Some("vendor_specific_error"));
    }

    #[test]
    fn detect_code_recognizes_standalone_status_codes() {
        assert_eq!(
            detect_code_from_text("HTTP 402 Payment"),
            Some(ProtocolErrorCode::InsufficientQuota)
        );
        assert_eq!(
            detect_code_from_text("status 403 Forbidden"),
            Some(ProtocolErrorCode::AuthenticationFailed)
        );
        assert_eq!(
            detect_code_from_text("500"),
            Some(ProtocolErrorCode::ServerError)
        );
        // 嵌在别的数字里不算。
        assert_eq!(detect_code_from_text("after 40130ms"), None);
        assert_eq!(detect_code_from_text("250403 tokens"), None);
        // 文案标记优先于状态码：上下文超限不会被 400 吞掉。
        assert_eq!(
            detect_code_from_text("400: context_length_exceeded"),
            Some(ProtocolErrorCode::ContextLengthExceeded)
        );
    }

    #[test]
    fn media_too_large_markers_cover_all_vendor_spellings() {
        for text in [
            "image_too_large",
            "File too large",
            "pdf_size_exceeded",
            "media_size",
            "maximum_image_size",
        ] {
            assert!(is_media_too_large(text), "for {text}");
        }
        assert!(!is_media_too_large("unsupported_format"));
    }
}
