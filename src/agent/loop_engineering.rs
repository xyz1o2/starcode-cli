use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::time::Duration;

/// Structured error feedback - includes error + relevant code context
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StructuredError {
    /// Error message
    pub error: String,
    /// Error category
    pub category: ErrorCategory,
    /// Relevant code context (file, line, surrounding code)
    pub code_context: Option<CodeContext>,
    /// Suggested fix approach
    pub suggestion: Option<String>,
    /// Whether this error is recoverable
    pub recoverable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum ErrorCategory {
    Compilation,
    Runtime,
    TestFailure,
    ToolExecution,
    Permission,
    NotFound,
    Timeout,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodeContext {
    pub file: String,
    pub line: usize,
    pub column: usize,
    pub surrounding_code: String,
    pub error_line: String,
}

impl StructuredError {
    /// Parse error from raw output and enrich with context
    pub fn from_tool_output(tool_name: &str, output: &str, error: &str) -> Self {
        let category = Self::categorize_error(tool_name, error);
        let recoverable = Self::is_recoverable(&category);
        let suggestion = Self::generate_suggestion(tool_name, &category, error);
        let code_context = Self::extract_code_context(output, error);

        StructuredError {
            error: error.to_string(),
            category,
            code_context,
            suggestion,
            recoverable,
        }
    }

    fn categorize_error(tool_name: &str, error: &str) -> ErrorCategory {
        let error_lower = error.to_lowercase();
        let contains_any =
            |needles: &[&str]| needles.iter().any(|needle| error_lower.contains(*needle));

        // 顺序即优先级。
        if contains_any(&["compilation", "compile", "syntax error", "cannot find"]) {
            return ErrorCategory::Compilation;
        }
        if contains_any(&["test"]) && contains_any(&["fail", "assert"]) {
            return ErrorCategory::TestFailure;
        }
        // 网络错误必须在 `not found` 之前判掉。`HTTP error: 404 Not Found` 本来会掉进
        // NotFound 分支，于是模型收到的建议是"用 glob/search 找到正确的文件路径" ——
        // 对 URL 抓取毫无意义，还正好把它推回搜索循环。
        if Self::is_network_error(&error_lower) {
            return ErrorCategory::ToolExecution;
        }
        if contains_any(&["permission", "access denied"]) {
            return ErrorCategory::Permission;
        }
        if contains_any(&["not found", "no such file"]) {
            return ErrorCategory::NotFound;
        }
        if contains_any(&["timeout", "timed out"]) {
            return ErrorCategory::Timeout;
        }
        if crate::core::tools::constants::resolve_registered_tool_name(tool_name) == "Bash" {
            return ErrorCategory::Runtime;
        }
        ErrorCategory::ToolExecution
    }

    /// 判断是不是网络/HTTP 层的失败（入参需已转小写）
    fn is_network_error(error_lower: &str) -> bool {
        const NETWORK_MARKERS: &[&str] = &[
            "http error",
            "http status",
            "connection refused",
            "connection reset",
            "connect error",
            "dns error",
            "certificate",
        ];
        error_lower.starts_with("http ")
            || NETWORK_MARKERS
                .iter()
                .any(|marker| error_lower.contains(*marker))
    }

    fn is_recoverable(category: &ErrorCategory) -> bool {
        match category {
            ErrorCategory::Compilation => true,
            ErrorCategory::Runtime => true,
            ErrorCategory::TestFailure => true,
            ErrorCategory::NotFound => true,
            ErrorCategory::Permission => false,
            ErrorCategory::Timeout => true,
            ErrorCategory::ToolExecution => true,
            ErrorCategory::Unknown => true,
        }
    }

    fn generate_suggestion(
        tool_name: &str,
        category: &ErrorCategory,
        error: &str,
    ) -> Option<String> {
        // 网络失败给网络建议 —— 而且明确说"重试同一个请求不会有别的结果"，别让模型
        // 把同一个 URL 反复抓
        if Self::is_network_error(&error.to_lowercase()) {
            return Some(
                "The request did not succeed and nothing was retrieved. Repeating the same \
                 request will fail the same way — use a different URL or source, or continue \
                 without this page."
                    .to_string(),
            );
        }

        match category {
            ErrorCategory::Compilation => {
                Some(crate::core::i18n::t1("agent.error.compilation_suggestion"))
            }
            ErrorCategory::TestFailure => {
                Some("Read the test output to understand what failed. Check if your changes broke existing behavior. Run the specific failing test to isolate the issue.".to_string())
            }
            ErrorCategory::NotFound => {
                Some(not_found_suggestion(tool_name))
            }
            ErrorCategory::Timeout => {
                Some("The operation timed out. Try breaking it into smaller steps or increasing the timeout.".to_string())
            }
            ErrorCategory::Permission => {
                Some("Permission denied. This operation requires elevated privileges.".to_string())
            }
            _ => None,
        }
    }

    fn extract_code_context(output: &str, error: &str) -> Option<CodeContext> {
        static PATTERNS: std::sync::LazyLock<[regex::Regex; 4]> = std::sync::LazyLock::new(|| {
            [
                regex::Regex::new(r#"at (\S+):(\d+)"#).expect("valid code context pattern"),
                regex::Regex::new(r#"(\S+):(\d+):\d+"#).expect("valid code context pattern"),
                regex::Regex::new(r#"in (\S+) line (\d+)"#).expect("valid code context pattern"),
                regex::Regex::new(r#"(\S+)\((\d+),"#).expect("valid code context pattern"),
            ]
        });

        for (text, error_line) in [(error, error), (output, output)] {
            for re in PATTERNS.iter() {
                let Some(cap) = re.captures(text) else {
                    continue;
                };
                let file = cap.get(1)?.as_str().to_string();
                let line = cap.get(2)?.as_str().parse().ok()?;

                return Some(CodeContext {
                    file,
                    line,
                    column: 0,
                    surrounding_code: String::new(),
                    error_line: error_line.lines().next().unwrap_or("").to_string(),
                });
            }
        }

        None
    }

    /// Format for display to user
    pub fn format_display(&self) -> String {
        let mut parts = Vec::new();

        parts.push(format!("[{:?}] {}", self.category, self.error));

        if let Some(ctx) = &self.code_context {
            parts.push(format!("  at {}:{}", ctx.file, ctx.line));
            if !ctx.surrounding_code.is_empty() {
                parts.push(format!("  {}", ctx.surrounding_code));
            }
        }

        if let Some(suggestion) = &self.suggestion {
            parts.push(format!("  → {}", suggestion));
        }

        parts.join("\n")
    }

    /// Convert to JSON value for embedding in tool results
    pub fn to_json_value(&self) -> serde_json::Value {
        serde_json::json!({
            "structured_error": {
                "error": self.error,
                "category": format!("{:?}", self.category),
                "code_context": self.code_context,
                "suggestion": self.suggestion,
                "recoverable": self.recoverable,
            }
        })
    }
}

/// Attempt history - tracks what was tried and what happened
#[derive(Debug, Clone)]
pub struct AttemptHistory {
    pub attempts: VecDeque<Attempt>,
    pub max_history: usize,
}

#[derive(Debug, Clone)]
pub struct Attempt {
    pub tool: String,
    pub action: String,
    pub result: AttemptResult,
    pub timestamp: i64,
}

#[derive(Debug, Clone)]
pub enum AttemptResult {
    Success,
    Failure(StructuredError),
    Partial(String),
}

impl AttemptHistory {
    pub fn new(max_history: usize) -> Self {
        Self {
            attempts: VecDeque::new(),
            max_history,
        }
    }

    pub fn record(&mut self, tool: &str, action: &str, result: AttemptResult) {
        self.attempts.push_back(Attempt {
            tool: tool.to_string(),
            action: action.to_string(),
            result,
            timestamp: chrono::Utc::now().timestamp(),
        });

        while self.attempts.len() > self.max_history {
            self.attempts.pop_front();
        }
    }

    /// Generate a compact summary of recent attempts
    pub fn summarize(&self) -> String {
        if self.attempts.is_empty() {
            return "No previous attempts.".to_string();
        }

        let mut summary = String::from("Recent attempts:\n");
        for (i, attempt) in self.attempts.iter().rev().take(5).enumerate() {
            let status = match &attempt.result {
                AttemptResult::Success => "",
                AttemptResult::Failure(_) => "",
                AttemptResult::Partial(_) => "~",
            };
            summary.push_str(&format!(
                "  {}. {} {} {} - {}\n",
                i + 1,
                status,
                attempt.tool,
                attempt.action,
                match &attempt.result {
                    AttemptResult::Success => "succeeded".to_string(),
                    AttemptResult::Failure(e) => format!("failed: {}", e.error),
                    AttemptResult::Partial(msg) => format!("partial: {}", msg),
                }
            ));
        }

        // Detect repeated failures
        let recent_failures: Vec<&Attempt> = self
            .attempts
            .iter()
            .rev()
            .take(3)
            .filter(|a| matches!(a.result, AttemptResult::Failure(_)))
            .collect();

        if recent_failures.len() >= 3 {
            summary
                .push_str("\nMultiple consecutive failures detected. Try a different approach.\n");
        }

        summary
    }

    /// Check if a specific error pattern is repeating
    pub fn is_repeating_failure(&self) -> bool {
        if self.attempts.len() < 5 {
            // Increased from 3 to 5
            return false;
        }

        let recent: Vec<&str> = self
            .attempts
            .iter()
            .rev()
            .take(5) // Check last 5 instead of 3
            .filter_map(|a| match &a.result {
                AttemptResult::Failure(e) => Some(e.error.as_str()),
                _ => None,
            })
            .collect();

        if recent.len() < 4 {
            // Need at least 4 out of 5 failures
            return false;
        }

        // Check if all recent failures have similar error messages
        // 按字符前缀比较：`e[..50]` 是字节切片，错误信息里带中文时会 panic。
        let prefix = |e: &str| -> Option<String> {
            let head: String = e.chars().take(50).collect();
            (head.chars().count() == 50).then_some(head)
        };
        let Some(first) = prefix(recent[0]) else {
            return false;
        };
        recent
            .iter()
            .all(|e| prefix(e).as_deref() == Some(first.as_str()))
    }
}

/// Tool call budget - limits tool calls per iteration
#[derive(Debug, Clone)]
pub struct ToolCallBudget {
    pub max_calls_per_turn: usize,
    pub max_calls_per_tool: usize,
    /// Whole-loop cap; `usize::MAX` keeps the existing uncapped behavior.
    pub max_calls_total: usize,
    pub calls_this_turn: usize,
    pub calls_total: usize,
    pub tool_calls: std::collections::HashMap<String, usize>,
    pub total_cost_estimate: f64,
    pub max_cost_per_turn: f64,
}

impl ToolCallBudget {
    pub fn new(max_calls_per_turn: usize, max_cost_per_turn: f64) -> Self {
        Self {
            max_calls_per_turn,
            max_calls_per_tool: 15, // Increased from 5 - SWE-bench needs more tool calls per tool
            max_calls_total: usize::MAX,
            calls_this_turn: 0,
            calls_total: 0,
            tool_calls: std::collections::HashMap::new(),
            total_cost_estimate: 0.0,
            max_cost_per_turn,
        }
    }

    /// Reset for new turn
    pub fn reset_turn(&mut self) {
        self.calls_this_turn = 0;
        self.tool_calls.clear();
        self.total_cost_estimate = 0.0;
    }

    /// Get budget summary
    pub fn summary(&self) -> String {
        format!(
            "Budget: {}/{} calls, ${:.2}/${:.2} cost",
            self.calls_this_turn,
            self.max_calls_per_turn,
            self.total_cost_estimate,
            self.max_cost_per_turn
        )
    }
}

/// Loop state - tracks the current state of the agent loop
///
/// # SWE-bench Completeness
///
/// This struct implements the loop engineering patterns needed for SWE-bench:
/// - **Turn tracking**: Limits total iterations to prevent infinite loops
/// - **Failure detection**: Tracks consecutive failures and adjusts strategy
/// - **Budget management**: Limits tool calls per turn to control costs
/// - **Attempt history**: Records what was tried to avoid repeating failures
/// - **Convergence detection**: Detects when the agent is stuck in a loop
/// - **Strategy adaptation**: Changes approach based on failure patterns
#[derive(Debug, Clone)]
pub struct LoopState {
    pub turn: usize,
    pub max_turns: usize,
    pub consecutive_failures: usize,
    pub consecutive_recoverable_errors: usize,
    pub max_consecutive_failures: usize,
    pub strategy: LoopStrategy,
    pub attempt_history: AttemptHistory,
    pub budget: ToolCallBudget,
    /// A hard task budget was reached; the next subagent request must be summary-only.
    pub force_final_summary: bool,
    /// 触发工具预算强制收尾的具体类别（供 runner 区分 max_turns 与 tool_budget）。
    pub budget_stop_label: Option<&'static str>,
    /// Tracks unique actions to detect loops (e.g. same file edit 3 times)
    pub recent_actions: VecDeque<String>,
    /// Maximum unique actions to track for loop detection
    pub max_recent_actions: usize,
}

#[derive(Debug, Clone)]
pub enum LoopStrategy {
    Normal,
    RetryWithDifferentArgs,
    FallbackToSimplerTool,
    BreakAndReport,
}

/// 循环预算的停止原因；正常轮次耗尽不能误报为连续失败。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LoopBudgetStop {
    MaxTurns,
    ConsecutiveFailures,
}

impl LoopState {
    pub fn new(max_turns: usize) -> Self {
        Self {
            turn: 0,
            max_turns,
            consecutive_failures: 0,
            consecutive_recoverable_errors: 0,
            max_consecutive_failures: 8, // Increased from 3 - SWE-bench tasks need more tolerance
            strategy: LoopStrategy::Normal,
            attempt_history: AttemptHistory::new(30), // Increased from 20
            budget: ToolCallBudget::new(50, 50.0), // Increased from (20, 2.0) - SWE-bench needs more budget
            force_final_summary: false,
            budget_stop_label: None,
            recent_actions: VecDeque::new(),
            max_recent_actions: 15, // Increased from 10
        }
    }

    /// Apply finite search-specific limits for the requested breadth without changing
    /// other agent types. `None` means the caller did not specify a breadth (medium).
    pub(crate) fn configure_explorer_budget(
        &mut self,
        breadth: Option<crate::core::agents::SearchBreadth>,
    ) {
        let budget = crate::core::agents::explorer_budget_for(breadth.unwrap_or_default());
        self.budget.max_calls_per_turn = budget.max_calls_per_turn;
        self.budget.max_calls_per_tool = budget.max_calls_per_tool;
        self.budget.max_calls_total = budget.max_calls_total;
    }

    /// Advance to next turn
    pub fn next_turn(&mut self) {
        self.turn += 1;
        self.budget.reset_turn();
    }

    /// 明确区分失败预算与正常轮次预算，同时触达时优先保留失败原因。
    pub(crate) fn budget_stop(&self) -> Option<LoopBudgetStop> {
        if self.consecutive_failures >= self.max_consecutive_failures {
            Some(LoopBudgetStop::ConsecutiveFailures)
        } else if self.turn >= self.max_turns {
            Some(LoopBudgetStop::MaxTurns)
        } else {
            None
        }
    }

    /// 当前轮已经计入预算，最后一个可用轮次留给子代理交回已有成果。
    pub(crate) fn is_final_turn(&self) -> bool {
        self.max_turns > 0 && self.turn == self.max_turns
    }

    /// 在末轮交接前预留两个可用工具轮次收敛，不改变预算或强制提前结束。
    pub(crate) fn should_warn_scope_convergence(&self) -> bool {
        !self.force_final_summary && self.max_turns >= 4 && self.turn == self.max_turns - 2
    }

    /// 检查是否还有可运行预算。
    pub fn should_continue(&self) -> bool {
        self.budget_stop().is_none()
    }

    /// Record a success
    pub fn record_success(&mut self, tool: &str, action: &str) {
        self.consecutive_failures = 0;
        self.consecutive_recoverable_errors = 0;
        self.strategy = LoopStrategy::Normal;
        self.attempt_history
            .record(tool, action, AttemptResult::Success);
        self.track_action(tool, action);
    }

    /// Record a failure
    pub fn record_failure(&mut self, tool: &str, action: &str, error: StructuredError) {
        // Track recoverable errors separately — they don't count as hard failures
        // but if they repeat too many times, we should still adjust strategy
        let is_recoverable = matches!(
            error.category,
            ErrorCategory::NotFound | ErrorCategory::Timeout | ErrorCategory::Compilation
        );

        if is_recoverable {
            self.consecutive_recoverable_errors += 1;
        } else {
            self.consecutive_failures += 1;
            self.consecutive_recoverable_errors = 0; // Reset on hard failure
        }
        self.attempt_history
            .record(tool, action, AttemptResult::Failure(error));
        self.track_action(tool, action);

        // Adjust strategy based on failure pattern - more tolerant for SWE-bench
        let effective_failures =
            self.consecutive_failures + (self.consecutive_recoverable_errors / 3); // 3 recoverable = 1 hard failure

        if self.is_action_loop_detected() && effective_failures >= 5 {
            self.strategy = LoopStrategy::BreakAndReport;
        } else if self.attempt_history.is_repeating_failure() && effective_failures >= 4 {
            self.strategy = LoopStrategy::FallbackToSimplerTool;
        } else if effective_failures >= self.max_consecutive_failures {
            self.strategy = LoopStrategy::BreakAndReport;
        } else if effective_failures >= 3 {
            self.strategy = LoopStrategy::RetryWithDifferentArgs;
        }
    }

    /// Track an action for loop detection
    fn track_action(&mut self, tool: &str, action: &str) {
        let key = format!("{}:{}", tool, action);
        self.recent_actions.push_back(key);
        while self.recent_actions.len() > self.max_recent_actions {
            self.recent_actions.pop_front();
        }
    }

    /// Detect if the agent is stuck in a loop (same action repeated 5+ times)
    pub fn is_action_loop_detected(&self) -> bool {
        if self.recent_actions.len() < 5 {
            // Increased from 3 to 5
            return false;
        }
        let last = self.recent_actions.back().unwrap();
        let count = self.recent_actions.iter().filter(|a| *a == last).count();
        count >= 5 // Increased from 3 to 5
    }

    /// Format loop state for display
    pub fn format_status(&self) -> String {
        format!(
            "Turn {}/{}, {} consecutive failures, strategy: {:?}, {}",
            self.turn,
            self.max_turns,
            self.consecutive_failures,
            self.strategy,
            self.budget.summary()
        )
    }

    /// Generate context summary for LLM
    pub fn generate_context_summary(&self) -> String {
        let mut summary = String::new();

        summary.push_str(&format!("{}\n", self.format_status()));
        summary.push_str(&self.attempt_history.summarize());

        match &self.strategy {
            LoopStrategy::Normal => {}
            LoopStrategy::RetryWithDifferentArgs => {
                summary.push_str("\nStrategy: Try a different approach or arguments.\n");
            }
            LoopStrategy::FallbackToSimplerTool => {
                summary.push_str("\nStrategy: Fall back to a simpler tool.\n");
            }
            LoopStrategy::BreakAndReport => {
                summary.push_str("\nStrategy: Break loop and report issue to user.\n");
            }
        }

        summary
    }
}
/// 恢复流程的重试计数器桶。此前所有桶都靠 `"llm_backoff:RateLimit"` / `"tool_failure:Bash"`
/// 这类拼出来的字符串区分，拼错或改名都不会被编译器发现；这里改成枚举，
/// 让每个桶在定义处就列清楚。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RetryBucket {
    Llm(crate::llm::error_kind::LlmErrorKind),
    PromptTooLong,
    MaxOutputTokens,
    RateLimit,
    Streaming,
    ToolFailure(String),
    CompilationError,
    TestFailure,
}

pub struct RecoveryManager {
    pub retry_counts: HashMap<RetryBucket, u32>,
    pub max_retries: u32,
    pub fallback_providers: Vec<String>,
    pub current_provider_index: usize,
    /// 记录已证明无效的恢复策略，避免重复尝试。
    pub failed_strategies: HashMap<RecoveryFailure, Vec<FailedStrategy>>,
    /// 工具失败历史（按工具名聚合的原始错误文本），与恢复策略无关。
    pub known_tool_failures: HashMap<String, Vec<String>>,
}

/// 恢复策略失效的归因域。
///
/// 以前这里拿错误文案当 key（`"prompt_too_long"` / `"max_output_tokens"`），
/// 和协议码没有任何关系：provider 换个说法就查不到，拼错也不会报错。
/// 现在由 [`crate::llm::error_kind::LlmErrorKind`] 的分类结果决定。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RecoveryFailure {
    ContextOverflow,
    OutputLimit,
    RateLimit,
}

/// 已证明无效的恢复策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailedStrategy {
    Compact,
    OutputEscalation,
    ProviderSwitch,
}

pub enum RecoveryAction {
    Continue,
    CompactAndRetry,
    SwitchProviderAndRetry,
    EscalateOutputTokens,
    InjectRecoveryMessage(String),
    StopWithError(String),
    CircuitBreakerCooldown(Duration),
    /// 回退到更简单的工具
    FallbackToSimplerTool {
        original_tool: String,
        fallback_tool: String,
        reason: String,
    },
    /// 用不同的参数重试
    RetryWithDifferentArgs {
        suggestion: String,
    },
    /// 跳过当前步骤，继续下一步
    SkipAndContinue {
        reason: String,
    },
}

impl RecoveryManager {
    pub fn new(fallback_providers: Vec<String>) -> Self {
        Self {
            retry_counts: HashMap::new(),
            max_retries: 3,
            fallback_providers,
            current_provider_index: 0,
            failed_strategies: HashMap::new(),
            known_tool_failures: HashMap::new(),
        }
    }

    /// Provider 错误预算只覆盖连续失败；一次成功响应后不能继续消耗旧请求的预算。
    /// 工具失败及其历史必须保留，避免成功读文件掩盖反复失败的编辑。
    pub(crate) fn reset_llm_retries(&mut self) {
        self.retry_counts.retain(|bucket, _| {
            matches!(
                bucket,
                RetryBucket::ToolFailure(_)
                    | RetryBucket::CompilationError
                    | RetryBucket::TestFailure
            )
        });
        self.current_provider_index = 0;
        self.failed_strategies.clear();
    }

    pub fn handle_error(
        &mut self,
        error: &AgentError,
        context: &RecoveryContext,
    ) -> RecoveryAction {
        match error {
            AgentError::PromptTooLong => self.handle_prompt_too_long(context),

            AgentError::MaxOutputTokens => self.handle_max_output_tokens(context),

            AgentError::RateLimit => self.handle_rate_limit(context),

            AgentError::StreamingError => self.handle_streaming_error(context),

            AgentError::ToolLoopDetected(signatures) => self.handle_tool_loop(signatures, context),

            AgentError::ToolExecutionFailed {
                tool_name,
                error_msg,
            } => self.handle_tool_failure(tool_name, error_msg, context),

            AgentError::CompilationError { error_msg } => {
                self.handle_compilation_error(error_msg, context)
            }

            AgentError::TestFailure { error_msg } => self.handle_test_failure(error_msg, context),
        }
    }

    fn handle_prompt_too_long(&mut self, _context: &RecoveryContext) -> RecoveryAction {
        let count = self
            .retry_counts
            .get(&RetryBucket::PromptTooLong)
            .copied()
            .unwrap_or(0);

        // 智能学习：如果某种策略已失败 2+ 次，跳过它
        let compact_failed = self
            .is_strategy_known_failed(RecoveryFailure::ContextOverflow, FailedStrategy::Compact);

        if count == 0 {
            self.retry_counts.insert(RetryBucket::PromptTooLong, 1);
            return RecoveryAction::CompactAndRetry;
        }
        if count == 1 {
            self.retry_counts.insert(RetryBucket::PromptTooLong, 2);
            // 又撞上同样的错误 → 上一轮压缩没有真正解决容量问题。
            self.record_failed_strategy(RecoveryFailure::ContextOverflow, FailedStrategy::Compact);
            if compact_failed {
                // 压缩已无效，直接停止
                return RecoveryAction::StopWithError(
                    "Context too long — compaction previously failed. Use /compact manually."
                        .to_string(),
                );
            }
            return RecoveryAction::CompactAndRetry;
        }

        self.record_failed_strategy(RecoveryFailure::ContextOverflow, FailedStrategy::Compact);
        RecoveryAction::StopWithError("Context too long after compression".to_string())
    }

    fn handle_max_output_tokens(&mut self, _context: &RecoveryContext) -> RecoveryAction {
        let count = self
            .retry_counts
            .get(&RetryBucket::MaxOutputTokens)
            .copied()
            .unwrap_or(0);

        if count < 3 {
            self.retry_counts
                .insert(RetryBucket::MaxOutputTokens, count + 1);

            if count == 0 {
                return RecoveryAction::EscalateOutputTokens;
            }

            // 后续重试使用更具体的指导
            let messages = [
                "Continue where you left off. Focus on completing the current step only.",
                "Break the remaining work into smaller pieces. Complete just one piece now.",
                "Provide a minimal working solution. You can improve it later.",
            ];

            let index = count as usize;
            return RecoveryAction::InjectRecoveryMessage(
                messages[index.min(messages.len() - 1)].to_string(),
            );
        }

        self.record_failed_strategy(
            RecoveryFailure::OutputLimit,
            FailedStrategy::OutputEscalation,
        );
        RecoveryAction::StopWithError("Max output tokens exceeded".to_string())
    }

    fn handle_rate_limit(&mut self, _context: &RecoveryContext) -> RecoveryAction {
        let count = self
            .retry_counts
            .get(&RetryBucket::RateLimit)
            .copied()
            .unwrap_or(0);

        // 学习驱动：如果之前 provider 切换失败过，跳过直接 cooldown
        let switch_failed = self
            .is_strategy_known_failed(RecoveryFailure::RateLimit, FailedStrategy::ProviderSwitch);

        // 至少切过一次、且已经用完全部后备 provider —— 这个策略才算失败。
        if self.current_provider_index > 0
            && self.current_provider_index >= self.fallback_providers.len()
        {
            self.record_failed_strategy(RecoveryFailure::RateLimit, FailedStrategy::ProviderSwitch);
        }

        if !switch_failed && self.current_provider_index < self.fallback_providers.len() {
            let _provider = self.fallback_providers[self.current_provider_index].clone();
            self.current_provider_index += 1;
            self.retry_counts.insert(RetryBucket::RateLimit, count + 1);
            return RecoveryAction::SwitchProviderAndRetry;
        }

        // 最多 3 次 cooldown 后停止，避免无限等待
        if count >= 3 {
            return RecoveryAction::StopWithError(
                "Rate limit persists after multiple cooldowns — try again later".to_string(),
            );
        }

        self.retry_counts.insert(RetryBucket::RateLimit, count + 1);
        // Exponential backoff instead of a fixed 60s: 30s → 60s → 90s.
        // A fixed 60s makes the UI appear frozen with zero feedback.
        let backoff_secs = 30 * (count + 1) as u64;
        RecoveryAction::CircuitBreakerCooldown(Duration::from_secs(backoff_secs))
    }

    /// 流式失败的兜底阶梯。
    ///
    /// 注意这里**不再压缩上下文** —— 走到这一步的错误已经被
    /// `LlmErrorKind` 排除了上下文超限和可退避的网络/5xx，剩下的是认不出来的
    /// 协议级失败。为一个不明原因的断流去压缩上下文，代价是永久丢历史，
    /// 而收益（万一真是长度问题）已经由 `PromptTooLong` 那条路覆盖了。
    fn handle_streaming_error(&mut self, _context: &RecoveryContext) -> RecoveryAction {
        let count = self
            .retry_counts
            .get(&RetryBucket::Streaming)
            .copied()
            .unwrap_or(0);

        if count < 2 {
            self.retry_counts.insert(RetryBucket::Streaming, count + 1);
            // 让模型知道上一轮是断流而不是它答错了，否则它会把不完整的
            // 回答当成已完成，接着往下走。
            return RecoveryAction::InjectRecoveryMessage(
                "The previous response was interrupted by a stream failure, not by you. \
                 Resume from where the output stopped."
                    .to_string(),
            );
        }

        RecoveryAction::StopWithError(
            "the stream failed repeatedly and could not be classified".to_string(),
        )
    }

    fn handle_tool_loop(
        &mut self,
        signatures: &[String],
        _context: &RecoveryContext,
    ) -> RecoveryAction {
        // 分析循环模式
        let loop_analysis = analyze_tool_loop(signatures);

        // 尝试打破循环
        if signatures.len() >= 2 {
            let last_tool = &signatures[signatures.len() - 1];
            let tool_name = extract_tool_name(last_tool);

            // 建议使用不同的工具
            if let Some(fallback) = suggest_alternative_tool(&tool_name) {
                return RecoveryAction::FallbackToSimplerTool {
                    original_tool: tool_name,
                    fallback_tool: fallback,
                    reason: format!("Breaking tool loop: {}", loop_analysis),
                };
            }
        }

        RecoveryAction::StopWithError(format!("Tool loop detected: {}", loop_analysis))
    }

    fn handle_tool_failure(
        &mut self,
        tool_name: &str,
        error_msg: &str,
        _context: &RecoveryContext,
    ) -> RecoveryAction {
        let key = RetryBucket::ToolFailure(tool_name.to_string());
        let count = self.retry_counts.get(&key).copied().unwrap_or(0);

        // 检查是否已知此工具的失败模式
        if let Some(failures) = self.known_tool_failures.get(tool_name) {
            if failures.contains(&error_msg.to_string()) {
                // 已知失败，建议替代方案
                if let Some(alternative) = suggest_alternative_tool(tool_name) {
                    return RecoveryAction::FallbackToSimplerTool {
                        original_tool: tool_name.to_string(),
                        fallback_tool: alternative,
                        reason: format!("Known failure: {}", error_msg),
                    };
                }
            }
        }

        if count < 2 {
            self.retry_counts.insert(key, count + 1);

            // 分析错误类型并提供建议
            let suggestion = analyze_tool_error(tool_name, error_msg);
            return RecoveryAction::RetryWithDifferentArgs { suggestion };
        }

        // 记录失败
        self.known_tool_failures
            .entry(tool_name.to_string())
            .or_default()
            .push(error_msg.to_string());

        // 尝试回退到更简单的工具
        if let Some(alternative) = suggest_alternative_tool(tool_name) {
            return RecoveryAction::FallbackToSimplerTool {
                original_tool: tool_name.to_string(),
                fallback_tool: alternative,
                reason: format!("Tool failed after retries: {}", error_msg),
            };
        }

        RecoveryAction::StopWithError(format!("Tool '{}' failed: {}", tool_name, error_msg))
    }

    fn handle_compilation_error(
        &mut self,
        error_msg: &str,
        _context: &RecoveryContext,
    ) -> RecoveryAction {
        let count = self
            .retry_counts
            .get(&RetryBucket::CompilationError)
            .copied()
            .unwrap_or(0);

        if count < 3 {
            self.retry_counts
                .insert(RetryBucket::CompilationError, count + 1);

            // 提供具体的修复建议
            let suggestion = analyze_compilation_error(error_msg);
            return RecoveryAction::RetryWithDifferentArgs { suggestion };
        }

        RecoveryAction::StopWithError(format!(
            "Compilation error persists after {} attempts: {}",
            count, error_msg
        ))
    }

    fn handle_test_failure(
        &mut self,
        error_msg: &str,
        _context: &RecoveryContext,
    ) -> RecoveryAction {
        let count = self
            .retry_counts
            .get(&RetryBucket::TestFailure)
            .copied()
            .unwrap_or(0);

        if count < 2 {
            self.retry_counts
                .insert(RetryBucket::TestFailure, count + 1);

            // 分析测试失败原因
            let suggestion = analyze_test_failure(error_msg);
            return RecoveryAction::RetryWithDifferentArgs { suggestion };
        }

        RecoveryAction::StopWithError(format!(
            "Test failure persists after {} attempts: {}",
            count, error_msg
        ))
    }

    /// 记录一个已证明无效的恢复策略。
    fn record_failed_strategy(&mut self, context: RecoveryFailure, strategy: FailedStrategy) {
        self.failed_strategies
            .entry(context)
            .or_default()
            .push(strategy);
    }

    /// 检查策略是否已被证明失败（避免重复尝试无效策略）。
    fn is_strategy_known_failed(&self, context: RecoveryFailure, strategy: FailedStrategy) -> bool {
        self.failed_strategies
            .get(&context)
            .is_some_and(|failures| failures.contains(&strategy))
    }
}

pub struct RecoveryContext {
    pub current_tokens: usize,
    pub max_tokens: usize,
    pub current_output_tokens: usize,
    pub max_output_tokens: usize,
    pub turn_count: u32,
    pub messages_since_last_compact: u32,
    pub last_tool_used: Option<String>,
    pub last_tool_error: Option<String>,
}

pub enum AgentError {
    PromptTooLong,
    MaxOutputTokens,
    RateLimit,
    StreamingError,
    ToolLoopDetected(Vec<String>),
    ToolExecutionFailed {
        tool_name: String,
        error_msg: String,
    },
    CompilationError {
        error_msg: String,
    },
    TestFailure {
        error_msg: String,
    },
}

/// 分析工具循环模式
fn analyze_tool_loop(signatures: &[String]) -> String {
    if signatures.is_empty() {
        return "unknown loop pattern".to_string();
    }

    let unique_tools: std::collections::HashSet<_> =
        signatures.iter().map(|s| extract_tool_name(s)).collect();

    if unique_tools.len() == 1 {
        "repeated call to same tool with same arguments".to_string()
    } else if unique_tools.len() == 2 {
        let tools: Vec<_> = unique_tools.into_iter().collect();
        format!("alternating between {} and {}", tools[0], tools[1])
    } else {
        format!("circular pattern involving {} tools", unique_tools.len())
    }
}

/// 从签名中提取工具名
fn extract_tool_name(signature: &str) -> String {
    signature
        .split('(')
        .next()
        .unwrap_or(signature)
        .trim()
        .to_string()
}

/// 建议替代工具
fn suggest_alternative_tool(tool_name: &str) -> Option<String> {
    // 入口归一：内部只匹配注册名
    let tool_name = crate::core::tools::constants::resolve_registered_tool_name(tool_name);
    match tool_name {
        "Bash" => Some("Grep".to_string()),
        "Write" => Some("Edit".to_string()),
        "Read" => Some("Grep".to_string()),
        "Grep" => Some("Glob".to_string()),
        "CodebaseSearch" => Some("Grep".to_string()),
        "MultiEdit" => Some("Edit".to_string()),
        _ => None,
    }
}

/// 按工具命名空间提供缺失目标建议，不把任务 ID 或可执行程序当成文件路径。
fn not_found_suggestion(tool_name: &str) -> String {
    match crate::core::tools::constants::resolve_registered_tool_name(tool_name) {
        "BashTaskOutput" | "TaskGet" | "TaskList" | "TaskUpdate" | "TaskOutput" | "TaskStop"
        | "Agent" => crate::core::i18n::t1("agent.error.task_not_found_suggestion"),
        "Read" | "ReadManyFiles" | "Edit" | "MultiEdit" | "SmartEdit" | "Write" | "LS" | "Glob"
        | "Grep" | "NotebookRead" | "NotebookEdit" => {
            crate::core::i18n::t1("agent.error.path_not_found_suggestion")
        }
        _ => crate::core::i18n::t1("agent.error.target_not_found_suggestion"),
    }
}

/// 分析工具错误并提供建议
fn analyze_tool_error(tool_name: &str, error_msg: &str) -> String {
    let error_lower = error_msg.to_lowercase();

    if error_lower.contains("permission denied") || error_lower.contains("access denied") {
        return "Check file permissions or try a different path".to_string();
    }

    if error_lower.contains("not found") || error_lower.contains("no such file") {
        return not_found_suggestion(tool_name);
    }

    if error_lower.contains("timeout") {
        return "Operation timed out; try a simpler approach or break into smaller steps"
            .to_string();
    }

    if error_lower.contains("syntax error") || error_lower.contains("parse error") {
        return "Check the syntax of your command or file content".to_string();
    }

    match tool_name {
        "Bash" => "Try a simpler command or break into multiple steps".to_string(),
        "Write" => "Ensure directory exists and you have write permissions".to_string(),
        "Edit" | "MultiEdit" => "Verify the exact text to replace exists in the file".to_string(),
        _ => format!("Try a different approach for '{}'", tool_name),
    }
}

/// 分析编译错误并提供建议
fn analyze_compilation_error(error_msg: &str) -> String {
    let error_lower = error_msg.to_lowercase();

    if error_lower.contains("unresolved import") || error_lower.contains("module not found") {
        return "Check import paths and ensure dependencies are installed".to_string();
    }

    if error_lower.contains("type mismatch") || error_lower.contains("expected") {
        return "Verify variable types match the expected signatures".to_string();
    }

    if error_lower.contains("borrow") || error_lower.contains("lifetime") {
        return "Review Rust ownership and borrowing rules; consider using references".to_string();
    }

    if error_lower.contains("undefined") || error_lower.contains("not defined") {
        return "Ensure all variables and functions are properly defined before use".to_string();
    }

    "Review the error location and fix the specific issue mentioned".to_string()
}

/// 分析测试失败并提供建议
fn analyze_test_failure(error_msg: &str) -> String {
    let error_lower = error_msg.to_lowercase();

    if error_lower.contains("assertion") {
        return "Check expected values vs actual values in the assertion".to_string();
    }

    if error_lower.contains("timeout") {
        return "Test timed out; check for infinite loops or slow operations".to_string();
    }

    if error_lower.contains("panic") {
        return "Test panicked; check for unwrap() calls or index out of bounds".to_string();
    }

    "Review the test failure details and fix the underlying issue".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn successful_provider_request_resets_only_provider_recovery_budgets() {
        let mut manager = RecoveryManager::new(vec!["backup".into()]);
        let tool = RetryBucket::ToolFailure("Edit".into());
        for bucket in [
            RetryBucket::Llm(crate::llm::error_kind::LlmErrorKind::StreamTimeout),
            RetryBucket::PromptTooLong,
            RetryBucket::MaxOutputTokens,
            RetryBucket::RateLimit,
            RetryBucket::Streaming,
            tool.clone(),
            RetryBucket::CompilationError,
            RetryBucket::TestFailure,
        ] {
            manager.retry_counts.insert(bucket, 3);
        }
        manager.current_provider_index = 1;
        manager.record_failed_strategy(RecoveryFailure::RateLimit, FailedStrategy::ProviderSwitch);
        manager
            .known_tool_failures
            .insert("Edit".into(), vec!["missing text".into()]);
        manager.reset_llm_retries();
        assert_eq!(manager.retry_counts.len(), 3);
        assert_eq!(manager.retry_counts.get(&tool), Some(&3));
        assert_eq!(
            manager.retry_counts.get(&RetryBucket::CompilationError),
            Some(&3)
        );
        assert_eq!(
            manager.retry_counts.get(&RetryBucket::TestFailure),
            Some(&3)
        );
        assert_eq!(manager.current_provider_index, 0);
        assert!(manager.failed_strategies.is_empty());
        assert_eq!(manager.known_tool_failures["Edit"], vec!["missing text"]);
    }

    /// 恢复策略失败记录必须类型化，且真正被后续查询命中。
    #[test]
    fn repeated_compaction_failure_is_recorded_and_observed() {
        let ctx = RecoveryContext {
            current_tokens: 10_000,
            max_tokens: 8_000,
            current_output_tokens: 100,
            max_output_tokens: 4_096,
            turn_count: 1,
            messages_since_last_compact: 0,
            last_tool_used: None,
            last_tool_error: None,
        };
        let mut manager = RecoveryManager::new(Vec::new());
        assert!(matches!(
            manager.handle_error(&AgentError::PromptTooLong, &ctx),
            RecoveryAction::CompactAndRetry
        ));
        assert!(matches!(
            manager.handle_error(&AgentError::PromptTooLong, &ctx),
            RecoveryAction::CompactAndRetry
        ));
        // 第三次：前两次压缩都没解决，策略已记录，必须停下。
        assert!(matches!(
            manager.handle_error(&AgentError::PromptTooLong, &ctx),
            RecoveryAction::StopWithError(_)
        ));
        assert!(manager
            .is_strategy_known_failed(RecoveryFailure::ContextOverflow, FailedStrategy::Compact));
    }

    #[test]
    fn explorer_budget_caps_turn_tool_and_total_calls() {
        let mut state = LoopState::new(12);
        state.configure_explorer_budget(None);
        assert_eq!(state.max_turns, 12);
        // 缺省（None）按 medium 档：每轮 8 / 每工具 6 / 总 128。
        assert_eq!(state.budget.max_calls_per_turn, 8);
        assert_eq!(state.budget.max_calls_per_tool, 6);
        assert_eq!(state.budget.max_calls_total, 128);
        assert!(!state.force_final_summary);
    }

    /// 广度档位确实改变工具预算，且 quick < medium < very_thorough。
    #[test]
    fn explorer_budget_changes_with_search_breadth() {
        use crate::core::agents::SearchBreadth;

        let budget_for = |breadth: SearchBreadth| {
            let mut state = LoopState::new(12);
            state.configure_explorer_budget(Some(breadth));
            (
                state.budget.max_calls_per_turn,
                state.budget.max_calls_per_tool,
                state.budget.max_calls_total,
            )
        };
        let quick = budget_for(SearchBreadth::Quick);
        let medium = budget_for(SearchBreadth::Medium);
        let thorough = budget_for(SearchBreadth::VeryThorough);
        assert_eq!(quick, (6, 5, 48));
        assert_eq!(medium, (8, 6, 128));
        assert_eq!(thorough, (12, 10, 192));
        assert!(quick.0 < medium.0 && medium.0 < thorough.0);
        assert!(quick.2 < medium.2 && medium.2 < thorough.2);
    }

    #[test]
    fn budget_stop_distinguishes_turn_limit_from_failures() {
        for limit in [1, 24, 28] {
            let mut state = LoopState::new(limit);
            for _ in 0..limit {
                assert!(state.should_continue());
                state.next_turn();
            }
            assert!(state.is_final_turn());
            assert!(!state.should_continue());
            assert_eq!(state.budget_stop(), Some(LoopBudgetStop::MaxTurns));
            assert_eq!(state.consecutive_failures, 0);
            state.consecutive_failures = state.max_consecutive_failures;
            assert_eq!(
                state.budget_stop(),
                Some(LoopBudgetStop::ConsecutiveFailures)
            );
        }
        let mut state = LoopState::new(24);
        state.consecutive_failures = state.max_consecutive_failures;
        assert!(!state.is_final_turn());
        assert_eq!(
            state.budget_stop(),
            Some(LoopBudgetStop::ConsecutiveFailures)
        );
        assert!(!LoopState::new(0).is_final_turn());
    }

    /// `HTTP error: 404 Not Found` 曾被判成 NotFound，于是建议模型"用 glob/search 找到
    /// 正确的文件路径" —— 对 URL 抓取毫无意义，还正好把它推回搜索循环。
    #[test]
    fn an_http_failure_is_not_reported_as_a_missing_file() {
        let err = StructuredError::from_tool_output(
            "WebFetch",
            "",
            "HTTP error: https://example.com/x returned 404 Not Found",
        );
        assert!(matches!(err.category, ErrorCategory::ToolExecution));

        let suggestion = err.suggestion.expect("network errors get a suggestion");
        assert!(!suggestion.contains("glob"));
        assert!(!suggestion.contains("file path"));
        assert!(suggestion.contains("Repeating the same request will fail the same way"));
    }

    #[test]
    fn scope_convergence_warning_leaves_tools_before_final_handoff() {
        for max_turns in [0, 1, 2, 3, 4, 12, 50] {
            let mut state = LoopState::new(max_turns);
            assert!(!state.should_warn_scope_convergence());
            for turn in 1..=max_turns {
                state.next_turn();
                assert_eq!(
                    state.should_warn_scope_convergence(),
                    max_turns >= 4 && turn == max_turns - 2,
                    "budget={max_turns}, turn={turn}"
                );
                if state.should_warn_scope_convergence() {
                    assert!(!state.is_final_turn());
                    state.force_final_summary = true;
                    assert!(!state.should_warn_scope_convergence());
                    state.force_final_summary = false;
                }
            }
        }
    }

    #[test]
    fn missing_targets_use_the_matching_tool_namespace() {
        crate::core::i18n::reset_for_tests();
        for tool in ["TaskGet", "TaskOutput", "BashTaskOutput", "Agent"] {
            let error = StructuredError::from_tool_output(tool, "", "Task 'agent-ended' not found");
            let advice = error.suggestion.unwrap();
            assert!(advice.contains("TaskOutput"), "{tool}: {advice}");
            assert!(!advice.contains("Glob"), "{tool}: {advice}");
            assert!(analyze_tool_error(tool, "not found").contains("TaskOutput"));
        }
        let advice = analyze_tool_error("Read", "No such file or directory (os error 2)");
        assert!(advice.contains("one targeted Glob"));
        assert!(advice.contains("Do not repeat"));
        let advice = analyze_tool_error("Bash", "command not found");
        assert!(!advice.contains("Glob"));
        assert!(advice.contains("missing command"));
    }

    #[test]
    fn a_real_missing_file_is_still_reported_as_not_found() {
        crate::core::i18n::reset_for_tests();
        let err = StructuredError::from_tool_output("Read", "", "no such file or directory");
        assert!(matches!(err.category, ErrorCategory::NotFound));
        assert!(err
            .suggestion
            .as_deref()
            .unwrap_or_default()
            .contains("Verify the file path"));
    }

    /// 网络判断不能抢走编译错误 —— 编译输出里出现 certificate/http 之类的词是常事。
    #[test]
    fn a_compilation_error_wins_over_the_network_check() {
        let err = StructuredError::from_tool_output(
            "Bash",
            "",
            "error: cannot find value `certificate` in this scope (compile)",
        );
        assert!(matches!(err.category, ErrorCategory::Compilation));
    }
}
