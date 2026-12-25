//! LLM 错误分类 —— 一份口径，两处使用。
//!
//! 之前 401/402 的判断写在 `client.rs` 里（还是两份重复的），
//! `agent_llm::handle_llm_error` 自己又按子串猜一遍 `AgentError`。
//! 结果是同一个 402 在两处得到两种结论：client 给了友好提示、恢复层当成
//! 通用流式错误去压缩上下文重试。
//!
//! 这里把分类收在一处：**能重试的**（限流 / 过载 / 5xx / 网络抖动）和
//! **重试也没用的**（认证 / 欠费 / 请求本身非法）必须分开 —— 对着一个
//! 余额耗尽的账号退避重试，只是把同一个错误重复三遍。
//!
//! 判定靠子串匹配：rig / reqwest / 各家 provider 的错误都是拼好的字符串，
//! 拿不到结构化的 status code。所以顺序有讲究 —— 先判精确的状态码和
//! 厂商文案，最后才落到宽泛的网络关键词上。

use crate::llm::protocol_error::{self, ProtocolError, ProtocolErrorCode};

/// LLM 调用失败的类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LlmErrorKind {
    /// 401 / 403 —— key 不对或没权限。重试无意义。
    Auth,
    /// 402 / 余额不足 / 配额耗尽 —— 要充钱或等配额重置。重试无意义。
    Quota,
    /// 429 —— 限流。退避后重试有效。
    RateLimit,
    /// 529 / overloaded —— 上游过载。退避后重试有效。
    Overloaded,
    /// 500 / 502 / 503 / 504 —— 上游故障。退避后重试可能有效。
    ServerError,
    /// 连接失败 / 超时 / DNS / 连接被重置 —— 本地或链路问题。重试有效。
    Network,
    /// 已发起流请求，但在等待窗口内没有收到 provider 事件。
    StreamTimeout,
    /// 思考阶段超过上限及宽限期，仍没有可用正文或工具调用。
    ThinkingTimeout,
    /// 上下文超限 —— 靠压缩而不是重试解决。
    ContextWindow,
    /// 请求里的**输出** token 上限超过模型允许值 —— provider 返回 400
    /// invalid_request_error，文案形如
    /// `max_tokens: 250000 > 64000, which is the maximum number of tokens allowed for this model`。
    ///
    /// 与 [`LlmErrorKind::ContextWindow`] 是两回事：那是**输入**装不下，
    /// 要压缩上下文；这里是**请求参数**越界，只能调小请求的上限。
    OutputLimit,
    /// 400 / 422 —— 请求本身非法（工具 schema、参数越界等）。重试无意义。
    BadRequest,
    /// 认不出来 —— 反代/网关的非标准状态码与文案都在此类（早期版本曾以此
    /// 为据给每个站点补关键词，后废弃：认不出的错误没有枚举完备性，比外部工具
    /// 的 `shouldRetry` 的 `status >= 500` 粗判差一个量级）。处理与 Network
    /// 同通道：进退避重试，不做上下文压缩。
    Unknown,
}

// 状态码 token 判定属于协议层，已搬到 `protocol_error.rs`。这里重导出，
// 保持 `llm::mentions_status_code` 这个既有调用面不变（client.rs / fallback）。
pub use crate::llm::protocol_error::mentions_status_code;

impl LlmErrorKind {
    /// 协议码 → 处置类别的直接映射。
    ///
    /// 返回 `None` 的不是"重复分类"，而是**协议层无法单独定级**：
    /// `InvalidRequest` 要靠文案分成 ContextWindow 或 BadRequest，
    /// `MediaTooLarge` 交给媒体恢复流程（它不该进重试阶梯）。
    fn from_protocol_code(code: ProtocolErrorCode) -> Option<Self> {
        Some(match code {
            ProtocolErrorCode::ContextLengthExceeded => Self::ContextWindow,
            ProtocolErrorCode::OutputLimitExceeded => Self::OutputLimit,
            ProtocolErrorCode::RateLimitExceeded => Self::RateLimit,
            ProtocolErrorCode::InsufficientQuota => Self::Quota,
            ProtocolErrorCode::AuthenticationFailed | ProtocolErrorCode::PermissionDenied => {
                Self::Auth
            }
            ProtocolErrorCode::Overloaded => Self::Overloaded,
            ProtocolErrorCode::ServiceUnavailable | ProtocolErrorCode::ServerError => {
                Self::ServerError
            }
            ProtocolErrorCode::InvalidRequest | ProtocolErrorCode::MediaTooLarge => return None,
        })
    }

    /// 按协议码 + 文案分类。调用方传原始错误文本即可。
    ///
    /// 协议码（`ProtocolErrorCode`）只回答"provider 说了什么"，本类型回答
    /// "agent 怎么处置"（能否重试 / UI 标签 / 下一步提示）。两者是**协议层
    /// 与处置层**的关系，不是重复：`InvalidRequest` 要靠文案分成 ContextWindow
    /// 或 BadRequest，`MediaTooLarge` 属于媒体恢复流程而非重试阶梯。
    pub fn classify(error: &str) -> Self {
        let lower = error.to_lowercase();
        let protocol = ProtocolError::parse(error);
        // `code` 已含 HTTP 状态码兜底；`text_code` 已含裸文本里的状态码 token。
        // 两条路径都归到 protocol_error.rs，这里不再单独判 status。
        let code = protocol.as_ref().and_then(|p| p.code);
        let text_code = protocol_error::detect_code_from_text(&lower);

        // 终止类：协议码或文案命中即停。文案优先于协议码 —— OpenAI 会用
        // 429 承载欠费，"credit balance" 这类词比码更能说明重试无效。
        let terminal = [text_code, code].into_iter().flatten().find(|c| {
            matches!(
                c,
                ProtocolErrorCode::InsufficientQuota
                    | ProtocolErrorCode::AuthenticationFailed
                    | ProtocolErrorCode::PermissionDenied
            )
        });
        if let Some(code) = terminal {
            return Self::from_protocol_code(code).expect("terminal codes are decisive");
        }

        // 输出上限越界必须排在 ContextWindow 之前：同一份
        // `context_length_exceeded` 码可能配着 `max_tokens` 越界的文案。
        if [code, text_code]
            .into_iter()
            .flatten()
            .any(|c| c == ProtocolErrorCode::OutputLimitExceeded)
        {
            return Self::OutputLimit;
        }

        // 协议码直接定级（限流 / 过载 / 5xx / 上下文超限 / 鉴权 / 配额）。
        if let Some(kind) = code.and_then(Self::from_protocol_code) {
            return kind;
        }
        if let Some(kind) = text_code.and_then(Self::from_protocol_code) {
            return kind;
        }

        // 已确定的请求错误优先于参数名中的 timeout、network 等单词。
        if [code, text_code].contains(&Some(ProtocolErrorCode::InvalidRequest)) {
            return Self::BadRequest;
        }

        // 本地 / 链路错误 —— 不属于协议码表。
        if lower.contains("thinking timeout") {
            return Self::ThinkingTimeout;
        }
        if lower.contains("stream idle timeout") {
            return Self::StreamTimeout;
        }
        if lower.contains("timed out")
            || lower.contains("timeout")
            || lower.contains("connection reset")
            || lower.contains("connection refused")
            || lower.contains("connection closed")
            || lower.contains("connection aborted")
            || lower.contains("broken pipe")
            || lower.contains("dns")
            || lower.contains("failed to lookup")
            || lower.contains("unexpected eof")
            || lower.contains("tls")
            || lower.contains("certificate")
            || lower.contains("error sending request")
            || lower.contains("network")
        {
            return Self::Network;
        }

        Self::Unknown
    }

    /// 退避重试是否有意义。
    pub fn is_retryable(self) -> bool {
        matches!(
            self,
            Self::RateLimit
                | Self::Overloaded
                | Self::ServerError
                | Self::Network
                | Self::StreamTimeout
                | Self::ThinkingTimeout
                | Self::Unknown
        )
    }

    /// 重试也不会变的错误 —— 应当立刻停下并告诉用户怎么修。
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Auth | Self::Quota | Self::BadRequest)
    }

    /// 给 UI 和日志用的短标签。
    pub fn label(self) -> String {
        match self {
            Self::ThinkingTimeout => return crate::core::i18n::t1("llm.error.thinking_timeout"),
            Self::Auth => "Auth Error",
            Self::Quota => "Quota / Billing",
            Self::RateLimit => "Rate Limit",
            Self::Overloaded => "Provider Overloaded",
            Self::ServerError => "Provider Error",
            Self::Network => "Network Error",
            Self::StreamTimeout => "Stream Timeout",
            Self::ContextWindow => "Context Overflow",
            Self::OutputLimit => "Output Limit",
            Self::BadRequest => "Bad Request",
            Self::Unknown => "Error",
        }
        .to_string()
    }

    /// 下一步该做什么。终止类错误必须有，否则用户只看到一串状态码。
    pub fn hint(self) -> Option<String> {
        match self {
            Self::ThinkingTimeout => {
                return Some(crate::core::i18n::t1("llm.error.thinking_timeout_hint"));
            }
            Self::Auth => Some(
                "The API key was rejected. Check it with `/provider` or set STAR_API_KEY, \
                 then retry.",
            ),
            Self::Quota => Some(
                "The account is out of balance or has exhausted its quota. Top up or wait for \
                 the quota to reset — retrying will fail the same way.",
            ),
            Self::RateLimit => Some(
                "Too many requests. The agent backs off automatically; slow down or switch \
                 model.",
            ),
            Self::Overloaded => Some(
                "The provider is overloaded. The agent retries with backoff; consider another \
                 model via `/model`.",
            ),
            Self::ServerError => {
                Some("The provider returned a server error. The agent retries with backoff.")
            }
            Self::StreamTimeout => Some(
                "No provider event arrived within the stream idle limit. The provider may be thinking or the gateway may be buffering. Adjust STAR_STREAM_IDLE_SECS or retry with another model.",
            ),
            Self::Network => Some(
                "Could not reach the provider. Check connectivity/proxy \
                 (HTTPS_PROXY) and STAR_BASE_URL.",
            ),
            Self::ContextWindow => Some(
                "The request exceeded the context window. Run `/compact`, or lower \
                 STAR_CONTEXT_WINDOW.",
            ),
            Self::OutputLimit => Some(
                "The request asked for more output tokens than the model allows. Lower \
                 STAR_MAX_TOKENS, or let the agent answer in smaller pieces.",
            ),
            Self::BadRequest => Some(
                "The provider rejected the request as malformed — usually an unsupported \
                 parameter or tool schema for this model.",
            ),
            Self::Unknown => None,
        }
        .map(str::to_string)
    }
}

/// 从多层包装的错误里剥出服务器返回的 message（
/// `API Error: <服务器消息>`）。
///
/// 错误到达用户面前时已经穿了两层本地壳：rig 的
/// `rig openai stream error: ProviderResponseError: {json}` 和适配层的
/// `Provider error: {…}`。这两层是工具链的错，不是服务器的错 —— 用户要看的是
/// JSON 里 `error.message` 那一句。剥壳顺序：先找服务器 JSON 的 `error.message`
/// / `message`，剥不出再退回剥本地壳前缀，都失败就原样返回。
///
/// 只读不诊断：分类仍走 `classify`（它要的是全文，状态码可能在壳里）。
pub fn server_message(error: &str) -> String {
    let mut current = error.trim();

    // ① 服务器 JSON：{"error":{"message":"…"}} 或 {"message":"…"}。
    //    从每个 `{` 起做括号配对（跳过字符串字面量），截出完整 JSON 再解析，
    //    第一个解析成功的胜出 —— 壳前缀里不会有 `{`，通常第一个就命中。
    for (start, ch) in current.char_indices() {
        if ch != '{' {
            continue;
        }
        let Some(end) = matching_brace(current, start) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&current[start..=end]) else {
            continue;
        };
        let msg = v
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
            .or_else(|| v.get("message").and_then(|m| m.as_str()));
        if let Some(msg) = msg {
            if !msg.trim().is_empty() {
                return msg.trim().to_string();
            }
        }
    }

    // ② 剥本地壳前缀（适配层 / rig 层），剩下的就是 rig 透传的原文
    const SHELL_PREFIXES: [&str; 3] = [
        "Provider error: ",
        "rig openai stream error: ",
        "ProviderResponseError: ",
    ];
    let mut changed = true;
    while changed {
        changed = false;
        for prefix in SHELL_PREFIXES {
            if let Some(rest) = current.strip_prefix(prefix) {
                current = rest.trim_start();
                changed = true;
            }
        }
    }
    current.to_string()
}

/// 从 `start`（必须指向 `{`）做括号配对，返回配对 `}` 的字节下标。
/// 字符串字面量内的括号与转义引号不计入。
fn matching_brace(s: &str, start: usize) -> Option<usize> {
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

/// 把原始错误包成"标签 + 下一步 + 原文"。用户看到的就是这一段。
///
/// 展示口径`API Error: <服务器消息>`：正文只放服务器
/// 返回的 message（`server_message` 剥掉工具壳），完整原文留给 debug 日志，
/// 不再怼在用户脸上。
pub fn diagnose(error: &str) -> String {
    let kind = LlmErrorKind::classify(error);
    let server = server_message(error);
    if kind == LlmErrorKind::BadRequest && !server.is_empty() {
        if server.starts_with("Bad Request: ") {
            return server;
        }
        return format!("Bad Request: {server}");
    }
    let mut out = format!("{}: ", kind.label());
    match kind.hint() {
        Some(hint) => out.push_str(&hint),
        None => out.push_str("The model call failed."),
    }
    if !server.is_empty() && !out.contains(&server) {
        out.push_str("\n\n");
        out.push_str(&server);
    }
    out
}

/// 从错误文本里抠出服务端建议的等待秒数。
///
/// 各家写法不一：`retry-after: 30`、`Retry-After: 30`、
/// `try again in 1.5s`、`please retry after 20 seconds`。抠不到就返回 None，
/// 由调用方用自己的指数退避。上限 120s —— 再长不如让用户自己决定。
pub fn retry_after_secs(error: &str) -> Option<u64> {
    let lower = error.to_lowercase();
    const MARKERS: [&str; 4] = ["retry-after", "retry after", "try again in", "retry in"];
    for marker in MARKERS {
        let Some(pos) = lower.find(marker) else {
            continue;
        };
        let tail = &lower[pos + marker.len()..];
        let digits: String = tail
            .chars()
            .skip_while(|c| !c.is_ascii_digit())
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        if digits.is_empty() {
            continue;
        }
        if let Ok(secs) = digits.parse::<f64>() {
            if secs.is_finite() && secs > 0.0 {
                return Some((secs.ceil() as u64).min(120));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn stream_timeout_is_not_a_connection_failure() {
        let error = "Stream idle timeout after 30.0s without a provider event";
        assert_eq!(
            super::LlmErrorKind::classify(error),
            super::LlmErrorKind::StreamTimeout
        );
        assert!(super::LlmErrorKind::classify(error).is_retryable());
        let message = super::diagnose(error);
        assert!(!message.contains("Could not reach"));
        assert!(message.contains("STAR_STREAM_IDLE_SECS"));
    }

    use super::*;

    #[test]
    fn quota_beats_generic_network_words() {
        // 关键回归：这条以前会因为含 "connection" 被判成可重试的网络错误。
        let err = "HTTP 402 Payment Required: Insufficient Balance (connection to api ok)";
        assert_eq!(LlmErrorKind::classify(err), LlmErrorKind::Quota);
        assert!(!LlmErrorKind::classify(err).is_retryable());
        assert!(LlmErrorKind::classify(err).is_terminal());
    }

    #[test]
    fn openai_quota_wording_is_quota_not_rate_limit() {
        // OpenAI 用 429 承载配额耗尽，文案里才有真相；重试无用，必须判成 Quota。
        let err = "429: You exceeded your current quota, please check your plan and billing";
        assert_eq!(LlmErrorKind::classify(err), LlmErrorKind::Quota);
    }

    #[test]
    fn classifies_retryable_kinds() {
        for (err, want) in [
            ("rig error: 429 Too Many Requests", LlmErrorKind::RateLimit),
            ("Error 529: overloaded_error", LlmErrorKind::Overloaded),
            ("502 Bad Gateway", LlmErrorKind::ServerError),
            (
                "error sending request for url (https://api.example.com)",
                LlmErrorKind::Network,
            ),
            ("operation timed out", LlmErrorKind::Network),
        ] {
            assert_eq!(LlmErrorKind::classify(err), want, "for {err}");
            assert!(want.is_retryable(), "{want:?} should be retryable");
        }
    }

    #[test]
    fn auth_and_bad_request_are_terminal() {
        let raw = r#"status 400 Bad Request: {"error":{"message":"Unsupported field: timeout"}}"#;
        assert_eq!(LlmErrorKind::classify(raw), LlmErrorKind::BadRequest);
        assert_eq!(diagnose(raw), "Bad Request: Unsupported field: timeout");
        assert_eq!(diagnose(&diagnose(raw)), diagnose(raw));
        assert_eq!(
            LlmErrorKind::classify("401 Unauthorized"),
            LlmErrorKind::Auth
        );
        assert_eq!(
            LlmErrorKind::classify("400 invalid_request_error: unsupported tool"),
            LlmErrorKind::BadRequest
        );
        assert!(LlmErrorKind::classify("401 Unauthorized").is_terminal());
    }

    #[test]
    fn context_window_is_neither_retryable_nor_terminal() {
        let kind = LlmErrorKind::classify("400: context_length_exceeded");
        assert_eq!(kind, LlmErrorKind::ContextWindow);
        assert!(!kind.is_retryable());
        assert!(!kind.is_terminal());
    }

    #[test]
    fn parses_server_suggested_delay() {
        assert_eq!(retry_after_secs("429, retry-after: 30"), Some(30));
        assert_eq!(retry_after_secs("Please try again in 1.5s"), Some(2));
        assert_eq!(retry_after_secs("retry after 20 seconds"), Some(20));
        assert_eq!(retry_after_secs("no hint here"), None);
        // 上限保护：别让服务端一个离谱的值把 UI 挂住一小时。
        assert_eq!(retry_after_secs("retry-after: 99999"), Some(120));
    }

    // ── 状态码必须按独立 token 匹配 ──
    // 下面是 `contains("401")` / `contains("403")` 时代的真实回归：provider
    // 错误文本里到处是数字，裸子串匹配会把网络超时、token 数、端口号当成
    // 认证失败。而 Auth 是终止类 —— agent 会停止重试，并让用户去换一个
    // 根本没坏的 key。
    #[test]
    fn digits_inside_other_numbers_are_not_status_codes() {
        assert_eq!(
            LlmErrorKind::classify("operation timed out after 40130ms"),
            LlmErrorKind::Network,
            "a timeout must not be reported as an auth failure"
        );
        assert_eq!(
            LlmErrorKind::classify("operation timed out after 40300ms"),
            LlmErrorKind::Network
        );
        assert_eq!(
            LlmErrorKind::classify(
                "400 invalid_request_error: prompt is too long: 250403 tokens > 200000 maximum"
            ),
            LlmErrorKind::ContextWindow,
            "token counts must not be read as status codes"
        );
        assert_eq!(
            LlmErrorKind::classify(
                "error sending request for url (https://api.example.com:4013/v1)"
            ),
            LlmErrorKind::Network,
            "a port number must not be read as a status code"
        );
    }

    #[test]
    fn a_timeout_must_stay_retryable() {
        // 误报的实际代价在这里：Auth 是终止类，超时是可退避重试的。
        let kind = LlmErrorKind::classify("operation timed out after 40130ms");
        assert!(kind.is_retryable());
        assert!(!kind.is_terminal(), "a timeout must never be terminal");
    }

    #[test]
    fn standalone_status_codes_still_match() {
        // 边界收紧后，真正的 401/403/429/502 一个都不能漏判 —— 这是修复的红线。
        for (err, want) in [
            (
                "Provider error: rig openai stream error: ProviderResponseError: status 403 Forbidden",
                LlmErrorKind::Auth,
            ),
            ("401 Unauthorized", LlmErrorKind::Auth),
            ("HTTP/1.1 429 Too Many Requests", LlmErrorKind::RateLimit),
            ("502 Bad Gateway", LlmErrorKind::ServerError),
            (
                r#"{"error":{"code":"403","message":"forbidden"}}"#,
                LlmErrorKind::Auth,
            ),
            ("Error 529: overloaded_error", LlmErrorKind::Overloaded),
            ("402 Payment Required", LlmErrorKind::Quota),
        ] {
            assert_eq!(LlmErrorKind::classify(err), want, "for {err}");
        }
    }

    #[test]
    fn mentions_status_code_respects_token_boundaries() {
        assert!(mentions_status_code("status 403 Forbidden", 403));
        assert!(mentions_status_code("HTTP/1.1 401", 401));
        assert!(mentions_status_code("503", 503));
        // 非独立 token 一律不算
        assert!(!mentions_status_code("after 40130ms", 401));
        assert!(!mentions_status_code("250403 tokens", 403));
        assert!(!mentions_status_code("localhost:4013", 401));
        assert!(!mentions_status_code("no numbers here", 401));
    }

    #[test]
    fn diagnose_keeps_the_original_text() {
        let out = diagnose("HTTP 402 Insufficient Balance");
        assert!(out.starts_with("Quota / Billing:"));
        // 无壳可剥：原文就是服务器 message，直接出现在正文里
        assert!(out.contains("Insufficient Balance"));
    }

    /// 真实回归（glowp 554）：正文只放服务器 message，本地工具壳
    /// （Provider error / rig openai stream error / ProviderResponseError）
    /// 不得出现在用户面前 —— 完整原文进 debug 日志即可。
    #[test]
    fn diagnose_strips_tool_shows_server_message() {
        let err = r#"Provider error: rig openai stream error: ProviderResponseError: {"error":{"message":"glowp: 554 : refused with no details (an empty reply, often from a firewall or proxy in front of the API rather than the API itself) (554: you can retry your request)","type":"api_error"}}"#;
        let out = diagnose(err);
        assert!(out.starts_with("Error: "));
        assert!(
            out.contains("glowp: 554 : refused with no details"),
            "应显示服务器 message，实际：{out}"
        );
        assert!(!out.contains("rig openai stream error"), "工具壳不外露");
        assert!(!out.contains("ProviderResponseError"), "工具壳不外露");
        assert!(!out.contains("Original error:"), "原文不再怼给用户");
    }

    /// 剥壳函数：JSON message / 裸前缀 / 无壳三种形态。
    #[test]
    fn server_message_extracts_from_wrapped_forms() {
        // 标准形态：{"error":{"message":…}}
        assert_eq!(
            server_message(
                r#"Provider error: rig openai stream error: ProviderResponseError: {"error":{"message":"boom happened","type":"api_error"}}"#
            ),
            "boom happened"
        );
        // 顶层 message 形态（部分网关这么发）
        assert_eq!(
            server_message(r#"{"message":"upstream timeout"}"#),
            "upstream timeout"
        );
        // 无 JSON：只剥本地壳前缀
        assert_eq!(
            server_message("Provider error: rig openai stream error: status 502 Bad Gateway"),
            "status 502 Bad Gateway"
        );
        // 完全无壳：原样返回
        assert_eq!(
            server_message("HTTP 402 Insufficient Balance"),
            "HTTP 402 Insufficient Balance"
        );
    }

    /// 协议码足以定级时，不依赖任何文案措辞。
    #[test]
    fn protocol_codes_classify_without_matching_wording() {
        for (err, want) in [
            (
                r#"{"error":{"code":"overloaded_error"}}"#,
                LlmErrorKind::Overloaded,
            ),
            (
                r#"{"error":{"code":"insufficient_quota"}}"#,
                LlmErrorKind::Quota,
            ),
            (
                r#"{"error":{"code":"context_length_exceeded"}}"#,
                LlmErrorKind::ContextWindow,
            ),
            (
                r#"{"error":{"code":"rate_limit_exceeded"}}"#,
                LlmErrorKind::RateLimit,
            ),
            (
                r#"{"error":{"type":"service_unavailable"}}"#,
                LlmErrorKind::ServerError,
            ),
            (
                r#"{"error":{"code":"max_output_tokens"}}"#,
                LlmErrorKind::OutputLimit,
            ),
        ] {
            assert_eq!(LlmErrorKind::classify(err), want, "for {err}");
        }
    }

    /// 终止类文案优先于可重试的协议码；不足以定级的码退回文案。
    #[test]
    fn terminal_wording_beats_a_generic_protocol_code() {
        let err = r#"{"error":{"code":"rate_limit_exceeded","message":"Your credit balance is too low"}}"#;
        assert_eq!(LlmErrorKind::classify(err), LlmErrorKind::Quota);

        // invalid_request_error 既表示上下文超限也表示参数非法，要看文案
        let err = r#"{"error":{"code":"invalid_request_error","message":"prompt is too long: 250000 tokens > 200000 maximum"}}"#;
        assert_eq!(LlmErrorKind::classify(err), LlmErrorKind::ContextWindow);
    }

    /// OpenAI 的输入/输出超限共用 context_length_exceeded，只有文案双信号能区分。
    #[test]
    fn output_overflow_beats_a_context_length_code() {
        let err = r#"{"error":{"code":"context_length_exceeded","message":"max_tokens: 250000 > 64000, which is the maximum number of tokens allowed for this model"}}"#;
        assert_eq!(LlmErrorKind::classify(err), LlmErrorKind::OutputLimit);
    }

    #[test]
    fn gateway_empty_reply_is_retryable_not_terminal() {
        // 真实回归：反代/网关在 API 前面直接断连，返回非标准状态码（实测
        // glowp 发 554），文案明说 "you can retry your request"。统一口径下
        // 不为任何站点枚举状态码 —— 而是 Unknown 走与 Network 同一条退避
        // 通道（见 backoff_retry），认不出的错误也以退避间隔重试而不是
        // 零间隔打完重试预算。
        let err = r#"Provider error: rig openai stream error: ProviderResponseError: {"error":{"message":"glowp: 554 : refused with no details (an empty reply, often from a firewall or proxy in front of the API rather than the API itself) (554: you can retry your request)","type":"api_error"}}"#;
        let kind = LlmErrorKind::classify(err);
        assert_eq!(kind, LlmErrorKind::Unknown);
        assert!(kind.is_retryable(), "554 empty reply must stay retryable");
        assert!(!kind.is_terminal());
    }
}
