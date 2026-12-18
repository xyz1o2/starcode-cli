/// 工具运行监督的影子阶段：能力与采样由适配器提供，策略只返回等待／后台建议。
///
/// 与权限门和进程控制解耦；没有允许执行、信号或 PID 接口。策略可替换，但只能产出
/// `Wait`／`Background` 两类建议；判断 future 由调用方 select 轮询并随调用销毁，
/// 不生成脱离生命周期的任务。错误和超时保守退回等待，任何阶段都不自动执行后台。
use crate::core::tools::tools::ToolResult;
use crate::llm::client::StarClient;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

const JUDGE_BUDGET: Duration = Duration::from_secs(2);
const RUNNING_SAMPLE_AFTER: Duration = Duration::from_secs(5);
const RULE_IDLE_THRESHOLD_MS: u64 = 3_000;
const MAX_ASSESSMENTS: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupervisorMode {
    Off,
    Shadow,
}

impl SupervisorMode {
    pub fn from_env() -> Self {
        Self::parse(std::env::var("STAR_RUNTIME_SUPERVISOR").ok().as_deref())
    }

    fn parse(value: Option<&str>) -> Self {
        match value {
            Some("shadow") => Self::Shadow,
            _ => Self::Off,
        }
    }
}

/// 分阶段开放开关：缺省沿用影子阶段；显式 off 或任何非法值都退回关闭。
/// 这里刻意没有 auto 值，避免任何后台动作被默认执行。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SupervisorPhase {
    Off,
    Shadow,
}

impl SupervisorPhase {
    pub fn from_env() -> Self {
        Self::parse(
            std::env::var("STAR_RUNTIME_SUPERVISOR_PHASE")
                .ok()
                .as_deref(),
        )
    }

    fn parse(value: Option<&str>) -> Self {
        match value {
            None | Some("shadow") => Self::Shadow,
            Some("off") => Self::Off,
            _ => Self::Off,
        }
    }
}

/// 策略选择只接受小写枚举；off 表示不启用新策略、沿用现有 provider judge。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SupervisorStrategyKind {
    Off,
    Provider,
    Rule,
    Mock,
}

impl SupervisorStrategyKind {
    pub fn from_env() -> Self {
        Self::parse(
            std::env::var("STAR_RUNTIME_SUPERVISOR_STRATEGY")
                .ok()
                .as_deref(),
        )
    }

    fn parse(value: Option<&str>) -> Self {
        match value {
            Some("provider") => Self::Provider,
            Some("rule") => Self::Rule,
            Some("mock") => Self::Mock,
            _ => Self::Off,
        }
    }
}

/// 只有影子模式且阶段为 shadow 时才允许采样。
fn effective_mode(mode: SupervisorMode, phase: SupervisorPhase) -> SupervisorMode {
    if mode == SupervisorMode::Shadow && phase == SupervisorPhase::Shadow {
        SupervisorMode::Shadow
    } else {
        SupervisorMode::Off
    }
}

/// 只发送固定类别，不把命令参数、目录或工具输出送给旁路模型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Workload {
    Build,
    Test,
    Install,
    Unknown,
}

impl Workload {
    pub fn from_shell(command: &str) -> Self {
        let mut words = command.split_whitespace();
        match (words.next(), words.next(), words.next()) {
            (Some("cargo"), Some("build" | "check" | "clippy"), _) => Self::Build,
            (Some("cargo"), Some("test"), _) | (Some("pytest"), _, _) => Self::Test,
            (Some("npm" | "pnpm" | "yarn"), Some("test"), _) => Self::Test,
            (Some("npm" | "pnpm" | "yarn"), Some("run"), Some("build")) => Self::Build,
            (Some("npm" | "pnpm" | "yarn"), Some("install" | "ci"), _) => Self::Install,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct RunCapabilities {
    pub background: bool,
    pub may_have_side_effects: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SamplePhase {
    Started,
    Running,
}

/// 监督接口只接收有界、结构化的运行事实；不接收主模型的授权声明。
#[derive(Debug, Clone, Serialize)]
pub struct RunSnapshot {
    pub phase: SamplePhase,
    pub workload: Workload,
    pub capabilities: RunCapabilities,
    pub elapsed_ms: u64,
    pub idle_ms: u64,
    pub output_bytes: u64,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Recommendation {
    Wait,
    Background,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JudgeFailure {
    Unavailable,
    InvalidResponse,
    Timeout,
    UnsupportedCapability,
}

#[async_trait::async_trait]
pub trait RuntimeJudge: Send + Sync {
    async fn assess(&self, snapshot: &RunSnapshot) -> Result<Recommendation, JudgeFailure>;
}

/// 可替换调度策略的统一抽象：建议集合只有 `Wait`／`Background`，
/// 不提供权限批准、进程终止或任何执行动作入口。
#[async_trait::async_trait]
pub trait SupervisorStrategy: Send + Sync {
    async fn recommend(&self, snapshot: &RunSnapshot) -> Result<Recommendation, JudgeFailure>;
}

/// 复用调用者当前 provider；不选择额外供应商，不变更主请求的 thinking 配置。
pub struct LlmRuntimeJudge {
    client: StarClient,
}

impl LlmRuntimeJudge {
    pub fn new(client: StarClient) -> Self {
        Self { client }
    }

    fn parse_response(content: &str) -> Result<Recommendation, JudgeFailure> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Reply {
            action: Recommendation,
        }
        if content.len() > 256 {
            return Err(JudgeFailure::InvalidResponse);
        }
        serde_json::from_str::<Reply>(content)
            .map(|reply| reply.action)
            .map_err(|_| JudgeFailure::InvalidResponse)
    }
}

#[async_trait::async_trait]
impl RuntimeJudge for LlmRuntimeJudge {
    async fn assess(&self, snapshot: &RunSnapshot) -> Result<Recommendation, JudgeFailure> {
        let system = crate::core::prompts::loader::load_prompt("runtime-supervisor.md");
        if system.trim().is_empty() {
            return Err(JudgeFailure::Unavailable);
        }
        let options = crate::llm::LlmRequestOptions {
            thinking_effort: Some(crate::types::ThinkingEffort::Off),
        };
        let response = self
            .client
            .chat_with_options(
                vec![
                    crate::types::StarMessage::system(system),
                    crate::types::StarMessage::user(
                        serde_json::to_string(snapshot).map_err(|_| JudgeFailure::Unavailable)?,
                    ),
                ],
                None,
                None,
                None,
                &options,
            )
            .await
            .map_err(|_| JudgeFailure::Unavailable)?;
        Self::parse_response(
            response
                .choices
                .first()
                .and_then(|choice| choice.message.content.as_deref())
                .unwrap_or_default(),
        )
    }
}

/// 把现有 provider judge 包装成策略；请求仍由 judge 负责，字段不变。
pub struct ProviderJudgeStrategy {
    judge: Arc<dyn RuntimeJudge>,
}

impl ProviderJudgeStrategy {
    pub fn new(judge: Arc<dyn RuntimeJudge>) -> Self {
        Self { judge }
    }
}

#[async_trait::async_trait]
impl SupervisorStrategy for ProviderJudgeStrategy {
    async fn recommend(&self, snapshot: &RunSnapshot) -> Result<Recommendation, JudgeFailure> {
        self.judge.assess(snapshot).await
    }
}

/// 确定性规则策略：只对已知的、运行足够久且近期无输出的任务建议后台。
#[derive(Debug, Default)]
pub struct RuleStrategy;

#[async_trait::async_trait]
impl SupervisorStrategy for RuleStrategy {
    async fn recommend(&self, snapshot: &RunSnapshot) -> Result<Recommendation, JudgeFailure> {
        let can_background = snapshot.capabilities.background
            && snapshot.phase == SamplePhase::Running
            && snapshot.workload != Workload::Unknown
            && snapshot.elapsed_ms >= RUNNING_SAMPLE_AFTER.as_millis() as u64
            && snapshot.idle_ms >= RULE_IDLE_THRESHOLD_MS;
        Ok(if can_background {
            Recommendation::Background
        } else {
            Recommendation::Wait
        })
    }
}

/// 纯 mock 策略：只返回预设建议或失败，并记录调用次数，不接触进程或权限。
#[derive(Debug, Clone)]
pub struct MockStrategy {
    outcome: Result<Recommendation, JudgeFailure>,
    calls: Arc<std::sync::atomic::AtomicUsize>,
}

impl MockStrategy {
    pub fn new(outcome: Result<Recommendation, JudgeFailure>) -> Self {
        Self {
            outcome,
            calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }

    pub fn wait() -> Self {
        Self::new(Ok(Recommendation::Wait))
    }

    pub fn background() -> Self {
        Self::new(Ok(Recommendation::Background))
    }

    pub fn calls(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl SupervisorStrategy for MockStrategy {
    async fn recommend(&self, _snapshot: &RunSnapshot) -> Result<Recommendation, JudgeFailure> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.outcome
    }
}

#[derive(Debug, Serialize)]
pub struct Assessment {
    snapshot: RunSnapshot,
    recommendation: Recommendation,
    failure: Option<JudgeFailure>,
}

type PendingAssessment = Pin<Box<dyn Future<Output = Assessment> + Send>>;

/// 每次工具调用独占的影子会话；无全局任务，不持有 child 或输出接收端。
pub struct ShadowSession {
    mode: SupervisorMode,
    phase: SupervisorPhase,
    strategy_kind: SupervisorStrategyKind,
    strategy: Option<Arc<dyn SupervisorStrategy>>,
    pending: Option<PendingAssessment>,
    attempts: usize,
    running_sampled: bool,
    failed: bool,
    assessments: Vec<Assessment>,
}

impl ShadowSession {
    /// 生产入口读取三个显式环境变量；未配置新策略时保持原有 provider judge 行为。
    pub fn new(mode: SupervisorMode, client: Option<StarClient>) -> Self {
        Self::with_selection(
            mode,
            SupervisorPhase::from_env(),
            SupervisorStrategyKind::from_env(),
            client,
        )
    }

    pub(crate) fn with_selection(
        mode: SupervisorMode,
        phase: SupervisorPhase,
        kind: SupervisorStrategyKind,
        client: Option<StarClient>,
    ) -> Self {
        let mode = effective_mode(mode, phase);
        let strategy = if mode != SupervisorMode::Shadow {
            None
        } else {
            match kind {
                SupervisorStrategyKind::Off | SupervisorStrategyKind::Provider => {
                    client.map(|client| {
                        let judge: Arc<dyn RuntimeJudge> = Arc::new(LlmRuntimeJudge::new(client));
                        Arc::new(ProviderJudgeStrategy::new(judge)) as Arc<dyn SupervisorStrategy>
                    })
                }
                SupervisorStrategyKind::Rule => {
                    Some(Arc::new(RuleStrategy) as Arc<dyn SupervisorStrategy>)
                }
                SupervisorStrategyKind::Mock => {
                    Some(Arc::new(MockStrategy::background()) as Arc<dyn SupervisorStrategy>)
                }
            }
        };
        Self::with_strategy(mode, phase, kind, strategy)
    }

    #[cfg(test)]
    pub(crate) fn with_judge(mode: SupervisorMode, judge: Option<Arc<dyn RuntimeJudge>>) -> Self {
        let strategy = judge.map(|judge| {
            Arc::new(ProviderJudgeStrategy::new(judge)) as Arc<dyn SupervisorStrategy>
        });
        Self::with_strategy(
            mode,
            SupervisorPhase::Shadow,
            SupervisorStrategyKind::Off,
            strategy,
        )
    }

    pub(crate) fn with_strategy(
        mode: SupervisorMode,
        phase: SupervisorPhase,
        kind: SupervisorStrategyKind,
        strategy: Option<Arc<dyn SupervisorStrategy>>,
    ) -> Self {
        Self {
            mode,
            phase,
            strategy_kind: kind,
            strategy,
            pending: None,
            attempts: 0,
            running_sampled: false,
            failed: false,
            assessments: Vec::new(),
        }
    }

    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// 启动采样只用于已知较慢类别；运行采样至多一次，失败后不继续消耗请求。
    pub fn sample(&mut self, snapshot: RunSnapshot) {
        if self.mode != SupervisorMode::Shadow
            || self.pending.is_some()
            || self.attempts >= MAX_ASSESSMENTS
            || self.failed
        {
            return;
        }
        match snapshot.phase {
            SamplePhase::Started if snapshot.workload == Workload::Unknown => return,
            SamplePhase::Started if self.attempts > 0 => return,
            SamplePhase::Running => {
                if self.running_sampled
                    || snapshot.elapsed_ms < RUNNING_SAMPLE_AFTER.as_millis() as u64
                {
                    return;
                }
                self.running_sampled = true;
            }
            _ => {}
        }
        let Some(strategy) = self.strategy.clone() else {
            return;
        };
        self.attempts += 1;
        self.pending = Some(Box::pin(async move {
            let result = tokio::time::timeout(JUDGE_BUDGET, strategy.recommend(&snapshot)).await;
            let result = result.unwrap_or(Err(JudgeFailure::Timeout));
            let result = match result {
                Ok(Recommendation::Background) if !snapshot.capabilities.background => {
                    Err(JudgeFailure::UnsupportedCapability)
                }
                other => other,
            };
            let (recommendation, failure) = match result {
                Ok(recommendation) => (recommendation, None),
                Err(failure) => (Recommendation::Wait, Some(failure)),
            };
            Assessment {
                snapshot,
                recommendation,
                failure,
            }
        }));
    }

    /// 仅在工具 select 内轮询；工具退出时 drop 本会话即丢弃未完成的请求。
    pub async fn next(&mut self) -> Assessment {
        match self.pending.as_mut() {
            Some(pending) => pending.await,
            None => std::future::pending().await,
        }
    }

    pub fn record(&mut self, assessment: Assessment) {
        self.pending = None;
        self.failed |= assessment.failure.is_some();
        crate::utils::logging::append_debug_log_line(&format!(
            "[RuntimeSupervisor] mode=shadow phase={:?} strategy={:?} recommendation={:?} failure={:?} elapsed_ms={}",
            self.phase,
            self.strategy_kind,
            assessment.recommendation,
            assessment.failure,
            assessment.snapshot.elapsed_ms,
        ));
        self.assessments.push(assessment);
    }

    pub fn annotate(&self, result: &mut ToolResult) {
        if self.mode != SupervisorMode::Shadow {
            return;
        }
        let metadata = serde_json::json!({
            "mode": "shadow",
            "phase": self.phase,
            "strategy": self.strategy_kind,
            "attempts": self.attempts,
            "available": self.strategy.is_some(),
            "unfinished": self.pending.is_some(),
            "assessments": self.assessments,
            "applied": false,
        });
        let data = result.data.get_or_insert_with(|| serde_json::json!({}));
        if let Some(data) = data.as_object_mut() {
            data.insert("runtime_supervisor".into(), metadata);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug)]
    struct RecordedRequest {
        messages: Vec<crate::types::StarMessage>,
        tools: Option<Vec<crate::types::StarTool>>,
        effort: Option<crate::types::ThinkingEffort>,
    }

    type RecordedRequests = Arc<std::sync::Mutex<Vec<RecordedRequest>>>;

    #[derive(Debug)]
    struct RecordingClient {
        seen: RecordedRequests,
        reply: Result<&'static str, &'static str>,
    }

    #[async_trait::async_trait]
    impl crate::llm::LlmClient for RecordingClient {
        async fn chat_completion(
            &self,
            _: Vec<crate::types::StarMessage>,
            _: Option<Vec<crate::types::StarTool>>,
        ) -> Result<crate::types::StarResponse, Box<dyn std::error::Error + Send + Sync>> {
            Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "test provider requires request options",
            )
            .into())
        }

        async fn chat_completion_with_options(
            &self,
            messages: Vec<crate::types::StarMessage>,
            tools: Option<Vec<crate::types::StarTool>>,
            options: &crate::llm::LlmRequestOptions,
        ) -> Result<crate::types::StarResponse, Box<dyn std::error::Error + Send + Sync>> {
            self.seen
                .lock()
                .expect("recording lock poisoned")
                .push(RecordedRequest {
                    messages,
                    tools,
                    effort: options.thinking_effort.clone(),
                });
            match self.reply {
                Ok(reply) => Ok(crate::types::StarResponse {
                    choices: vec![crate::types::StarChoice {
                        message: crate::types::StarMessage::assistant(reply),
                        finish_reason: "stop".into(),
                    }],
                    usage: None,
                }),
                Err(message) => Err(std::io::Error::new(std::io::ErrorKind::Other, message).into()),
            }
        }

        fn get_model_info(&self) -> Option<crate::llm::ModelInfo> {
            None
        }
    }

    fn recording_client(
        reply: Result<&'static str, &'static str>,
    ) -> (StarClient, RecordedRequests) {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        // 内层替身完全截断 provider 调用；回环地址只是构造配置，不进行网络请求。
        let client = StarClient::new(
            "offline-test-key",
            Some("gpt-4o".into()),
            Some("http://127.0.0.1:9/v1".into()),
            Some(true),
            None,
        )
        .with_inner_for_test(Box::new(RecordingClient {
            seen: seen.clone(),
            reply,
        }));
        (client, seen)
    }

    struct FakeJudge {
        calls: Arc<AtomicUsize>,
        result: Result<Recommendation, JudgeFailure>,
        hang: bool,
    }

    #[async_trait::async_trait]
    impl RuntimeJudge for FakeJudge {
        async fn assess(&self, _: &RunSnapshot) -> Result<Recommendation, JudgeFailure> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.hang {
                std::future::pending().await
            } else {
                self.result
            }
        }
    }

    fn snapshot(phase: SamplePhase) -> RunSnapshot {
        RunSnapshot {
            phase,
            workload: Workload::Build,
            capabilities: RunCapabilities {
                background: true,
                may_have_side_effects: true,
            },
            elapsed_ms: 5000,
            idle_ms: 1000,
            output_bytes: 4096,
        }
    }

    fn session(
        result: Result<Recommendation, JudgeFailure>,
        hang: bool,
    ) -> (ShadowSession, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let judge = Arc::new(FakeJudge {
            calls: calls.clone(),
            result,
            hang,
        });
        (
            ShadowSession::with_judge(SupervisorMode::Shadow, Some(judge)),
            calls,
        )
    }

    #[test]
    fn mode_is_opt_in_and_does_not_accept_auto() {
        for value in [
            None,
            Some("off"),
            Some("auto"),
            Some("true"),
            Some("SHADOW"),
        ] {
            assert_eq!(SupervisorMode::parse(value), SupervisorMode::Off);
        }
        assert_eq!(
            SupervisorMode::parse(Some("shadow")),
            SupervisorMode::Shadow
        );
    }

    #[test]
    fn strategy_and_phase_env_are_lowercase_enums_with_off_fallback() {
        assert_eq!(
            SupervisorStrategyKind::parse(None),
            SupervisorStrategyKind::Off
        );
        assert_eq!(
            SupervisorStrategyKind::parse(Some("provider")),
            SupervisorStrategyKind::Provider
        );
        assert_eq!(
            SupervisorStrategyKind::parse(Some("rule")),
            SupervisorStrategyKind::Rule
        );
        assert_eq!(
            SupervisorStrategyKind::parse(Some("mock")),
            SupervisorStrategyKind::Mock
        );
        for value in [
            Some("off"),
            Some("Rule"),
            Some("RULES"),
            Some("mock "),
            Some("auto"),
            Some("shadow"),
            Some(""),
        ] {
            assert_eq!(
                SupervisorStrategyKind::parse(value),
                SupervisorStrategyKind::Off
            );
        }

        assert_eq!(SupervisorPhase::parse(None), SupervisorPhase::Shadow);
        assert_eq!(
            SupervisorPhase::parse(Some("shadow")),
            SupervisorPhase::Shadow
        );
        assert_eq!(SupervisorPhase::parse(Some("off")), SupervisorPhase::Off);
        for value in [Some("SHADOW"), Some("auto"), Some("true"), Some("")] {
            assert_eq!(SupervisorPhase::parse(value), SupervisorPhase::Off);
        }
    }

    #[test]
    fn phase_gate_disables_every_strategy_without_auto_rollout() {
        let (client, seen) = recording_client(Ok(r#"{"action":"background"}"#));
        for phase in [SupervisorPhase::Off] {
            let mut session = ShadowSession::with_selection(
                SupervisorMode::Shadow,
                phase,
                SupervisorStrategyKind::Mock,
                Some(client.clone()),
            );
            session.sample(snapshot(SamplePhase::Started));
            assert!(!session.has_pending());
        }
        let mut off_mode = ShadowSession::with_selection(
            SupervisorMode::Off,
            SupervisorPhase::Shadow,
            SupervisorStrategyKind::Rule,
            Some(client),
        );
        off_mode.sample(snapshot(SamplePhase::Started));
        assert!(!off_mode.has_pending());
        assert!(seen.lock().expect("录制锁被污染").is_empty());
    }

    #[tokio::test]
    async fn explicit_strategy_selection_uses_only_the_chosen_adapter() {
        let (client, seen) = recording_client(Ok(r#"{"action":"background"}"#));

        let mut rules = ShadowSession::with_selection(
            SupervisorMode::Shadow,
            SupervisorPhase::Shadow,
            SupervisorStrategyKind::Rule,
            Some(client.clone()),
        );
        rules.sample(snapshot(SamplePhase::Started));
        let assessment = rules.next().await;
        assert_eq!(assessment.recommendation, Recommendation::Wait);
        rules.record(assessment);
        assert!(seen.lock().expect("录制锁被污染").is_empty());

        let mut mock = ShadowSession::with_selection(
            SupervisorMode::Shadow,
            SupervisorPhase::Shadow,
            SupervisorStrategyKind::Mock,
            None,
        );
        mock.sample(snapshot(SamplePhase::Started));
        let assessment = mock.next().await;
        assert_eq!(assessment.recommendation, Recommendation::Background);
        mock.record(assessment);
        assert!(seen.lock().expect("录制锁被污染").is_empty());

        let mut provider = ShadowSession::with_selection(
            SupervisorMode::Shadow,
            SupervisorPhase::Shadow,
            SupervisorStrategyKind::Provider,
            Some(client),
        );
        provider.sample(snapshot(SamplePhase::Started));
        let assessment = provider.next().await;
        assert_eq!(assessment.recommendation, Recommendation::Background);
        provider.record(assessment);
        assert_eq!(seen.lock().expect("录制锁被污染").len(), 1);
    }

    #[tokio::test]
    async fn rule_strategy_only_suggests_background_for_quiet_known_running_work() {
        let rule = RuleStrategy;
        let mut running = snapshot(SamplePhase::Running);
        running.idle_ms = RULE_IDLE_THRESHOLD_MS;
        assert_eq!(
            rule.recommend(&running).await,
            Ok(Recommendation::Background)
        );

        let mut quiet_start = running.clone();
        quiet_start.phase = SamplePhase::Started;
        assert_eq!(rule.recommend(&quiet_start).await, Ok(Recommendation::Wait));

        let mut active = running.clone();
        active.idle_ms = RULE_IDLE_THRESHOLD_MS - 1;
        assert_eq!(rule.recommend(&active).await, Ok(Recommendation::Wait));

        let mut unknown = running.clone();
        unknown.workload = Workload::Unknown;
        assert_eq!(rule.recommend(&unknown).await, Ok(Recommendation::Wait));

        let mut no_capability = running.clone();
        no_capability.capabilities.background = false;
        assert_eq!(
            rule.recommend(&no_capability).await,
            Ok(Recommendation::Wait)
        );
    }

    #[tokio::test]
    async fn provider_strategy_errors_and_timeout_fall_back_to_wait() {
        let (client, _) = recording_client(Err("PRIVATE_PROVIDER_ERROR"));
        let mut failed = ShadowSession::with_selection(
            SupervisorMode::Shadow,
            SupervisorPhase::Shadow,
            SupervisorStrategyKind::Provider,
            Some(client),
        );
        failed.sample(snapshot(SamplePhase::Started));
        let assessment = failed.next().await;
        assert_eq!(assessment.recommendation, Recommendation::Wait);
        assert_eq!(assessment.failure, Some(JudgeFailure::Unavailable));

        let judge: Arc<dyn RuntimeJudge> = Arc::new(FakeJudge {
            calls: Arc::new(AtomicUsize::new(0)),
            result: Ok(Recommendation::Background),
            hang: true,
        });
        let mut timed_out = ShadowSession::with_strategy(
            SupervisorMode::Shadow,
            SupervisorPhase::Shadow,
            SupervisorStrategyKind::Provider,
            Some(Arc::new(ProviderJudgeStrategy::new(judge)) as Arc<dyn SupervisorStrategy>),
        );
        timed_out.sample(snapshot(SamplePhase::Started));
        let assessment = tokio::time::timeout(Duration::from_secs(3), timed_out.next())
            .await
            .expect("策略判断不应超过外层测试等待");
        assert_eq!(assessment.recommendation, Recommendation::Wait);
        assert_eq!(assessment.failure, Some(JudgeFailure::Timeout));
    }

    #[tokio::test]
    async fn mock_background_recommendation_is_recorded_but_never_applied() {
        let mock = MockStrategy::background();
        let mut session = ShadowSession::with_strategy(
            SupervisorMode::Shadow,
            SupervisorPhase::Shadow,
            SupervisorStrategyKind::Mock,
            Some(Arc::new(mock.clone()) as Arc<dyn SupervisorStrategy>),
        );
        session.sample(snapshot(SamplePhase::Started));
        let assessment = session.next().await;
        assert_eq!(assessment.recommendation, Recommendation::Background);
        assert_eq!(assessment.failure, None);
        session.record(assessment);
        assert_eq!(mock.calls(), 1);

        let mut result = ToolResult {
            output: "原始输出".into(),
            data: Some(serde_json::json!({"task_id":"已有任务"})),
            ..Default::default()
        };
        session.annotate(&mut result);
        assert_eq!(result.output, "原始输出");
        let data = result.data.expect("标注应保留原数据");
        assert_eq!(data["task_id"], "已有任务");
        assert_eq!(data["runtime_supervisor"]["strategy"], "mock");
        assert_eq!(data["runtime_supervisor"]["phase"], "shadow");
        assert_eq!(data["runtime_supervisor"]["applied"], false);
        assert_eq!(data["runtime_supervisor"]["attempts"], 1);
    }

    #[tokio::test]
    async fn mock_failure_falls_back_to_wait_and_consumes_no_retry() {
        let mock = MockStrategy::new(Err(JudgeFailure::InvalidResponse));
        let mut session = ShadowSession::with_strategy(
            SupervisorMode::Shadow,
            SupervisorPhase::Shadow,
            SupervisorStrategyKind::Mock,
            Some(Arc::new(mock.clone()) as Arc<dyn SupervisorStrategy>),
        );
        session.sample(snapshot(SamplePhase::Started));
        let assessment = session.next().await;
        assert_eq!(assessment.recommendation, Recommendation::Wait);
        assert_eq!(assessment.failure, Some(JudgeFailure::InvalidResponse));
        session.record(assessment);
        session.sample(snapshot(SamplePhase::Running));
        assert!(!session.has_pending());
        assert_eq!(mock.calls(), 1);
    }

    #[test]
    fn response_is_strict_and_has_no_permission_or_kill_action() {
        assert_eq!(
            LlmRuntimeJudge::parse_response(r#"{"action":"background"}"#),
            Ok(Recommendation::Background)
        );
        assert_eq!(
            LlmRuntimeJudge::parse_response(r#"{"action":"wait"}"#),
            Ok(Recommendation::Wait)
        );
        for text in [
            "",
            "background",
            r#"{"action":"kill"}"#,
            r#"{"action":"allow"}"#,
            r#"{"action":"wait","reason":"background"}"#,
            "```json\n{\"action\":\"background\"}\n```",
            r#"{"action":"wait","action":"background"}"#,
        ] {
            assert_eq!(
                LlmRuntimeJudge::parse_response(text),
                Err(JudgeFailure::InvalidResponse)
            );
        }
    }

    #[test]
    fn response_size_limit_is_enforced_before_json_parsing() {
        let valid = r#"{"action":"wait"}"#;
        let at_limit = format!("{valid}{}", " ".repeat(256 - valid.len()));
        assert_eq!(at_limit.len(), 256);
        assert_eq!(
            LlmRuntimeJudge::parse_response(&at_limit),
            Ok(Recommendation::Wait)
        );
        let oversized = format!("{at_limit} ");
        assert_eq!(
            LlmRuntimeJudge::parse_response(&oversized),
            Err(JudgeFailure::InvalidResponse)
        );
    }

    #[tokio::test]
    async fn unknown_work_is_sampled_only_once_at_the_running_threshold() {
        let (mut session, calls) = session(Ok(Recommendation::Wait), false);
        let mut sample = snapshot(SamplePhase::Started);
        sample.workload = Workload::Unknown;
        session.sample(sample.clone());
        assert!(!session.has_pending());
        sample.phase = SamplePhase::Running;
        sample.elapsed_ms = 4999;
        session.sample(sample.clone());
        assert!(!session.has_pending());
        sample.elapsed_ms = 5000;
        session.sample(sample.clone());
        assert!(session.has_pending());
        let assessment = session.next().await;
        assert!(matches!(assessment.snapshot.phase, SamplePhase::Running));
        assert_eq!(assessment.snapshot.workload, Workload::Unknown);
        session.record(assessment);
        sample.elapsed_ms = 10000;
        session.sample(sample);
        assert!(!session.has_pending());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn observations_are_bounded_and_never_applied() {
        let (mut session, calls) = session(Ok(Recommendation::Background), false);
        let mut started = snapshot(SamplePhase::Started);
        started.elapsed_ms = 0;
        session.sample(started);
        // 启动判断未完成时，不能被运行中采样替换，也不能消耗后者的额度。
        session.sample(snapshot(SamplePhase::Running));
        let assessment = session.next().await;
        assert!(matches!(assessment.snapshot.phase, SamplePhase::Started));
        assert_eq!(assessment.snapshot.elapsed_ms, 0);
        session.record(assessment);
        session.sample(snapshot(SamplePhase::Started));
        assert!(!session.has_pending());
        let mut early = snapshot(SamplePhase::Running);
        early.elapsed_ms = 4999;
        session.sample(early);
        assert!(!session.has_pending());
        session.sample(snapshot(SamplePhase::Running));
        let assessment = session.next().await;
        assert!(matches!(assessment.snapshot.phase, SamplePhase::Running));
        session.record(assessment);
        session.sample(snapshot(SamplePhase::Running));
        assert!(!session.has_pending());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let mut result = ToolResult {
            output: "original".into(),
            data: Some(serde_json::json!({"task_id":"existing"})),
            ..Default::default()
        };
        session.annotate(&mut result);
        assert_eq!(result.output, "original");
        let data = result.data.unwrap();
        assert_eq!(data["task_id"], "existing");
        assert_eq!(data["runtime_supervisor"]["applied"], false);
        assert_eq!(data["runtime_supervisor"]["attempts"], 2);
    }

    #[tokio::test]
    async fn failure_disables_retries_and_unsupported_background_falls_back() {
        let (mut session, _) = session(Ok(Recommendation::Background), false);
        let mut sample = snapshot(SamplePhase::Started);
        sample.capabilities.background = false;
        session.sample(sample);
        let assessment = session.next().await;
        assert_eq!(assessment.recommendation, Recommendation::Wait);
        assert_eq!(
            assessment.failure,
            Some(JudgeFailure::UnsupportedCapability)
        );
        session.record(assessment);
        session.sample(snapshot(SamplePhase::Running));
        assert!(!session.has_pending());
    }

    #[tokio::test]
    async fn provider_error_falls_back_without_raw_error_text() {
        let (mut session, _) = session(Err(JudgeFailure::Unavailable), false);
        session.sample(snapshot(SamplePhase::Started));
        let assessment = session.next().await;
        assert_eq!(assessment.recommendation, Recommendation::Wait);
        assert_eq!(assessment.failure, Some(JudgeFailure::Unavailable));
    }

    #[tokio::test]
    async fn judge_has_a_separate_timeout_budget() {
        let (mut session, _) = session(Ok(Recommendation::Background), true);
        session.sample(snapshot(SamplePhase::Started));
        let assessment = tokio::time::timeout(Duration::from_secs(3), session.next())
            .await
            .unwrap();
        assert_eq!(assessment.failure, Some(JudgeFailure::Timeout));
        assert_eq!(assessment.recommendation, Recommendation::Wait);
    }

    #[tokio::test]
    async fn off_and_unknown_short_work_do_not_call_judge() {
        let (mut session, calls) = session(Ok(Recommendation::Background), false);
        let mut sample = snapshot(SamplePhase::Started);
        sample.workload = Workload::Unknown;
        session.sample(sample);
        let mut sample = snapshot(SamplePhase::Running);
        sample.elapsed_ms = 4999;
        session.sample(sample);
        assert!(!session.has_pending());
        session.mode = SupervisorMode::Off;
        session.sample(snapshot(SamplePhase::Started));
        assert!(!session.has_pending());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let mut result = ToolResult::default();
        session.annotate(&mut result);
        assert!(result.data.is_none());
    }

    #[tokio::test]
    async fn short_tool_completion_does_not_wait_for_pending_judge() {
        let (mut session, calls) = session(Ok(Recommendation::Background), true);
        session.sample(snapshot(SamplePhase::Started));
        tokio::select! {
            _ = session.next() => panic!("hanging judge unexpectedly completed"),
            _ = tokio::task::yield_now() => {}
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(session.has_pending());
        drop(session);
    }

    #[test]
    fn request_contains_only_fixed_categories_and_metrics() {
        let secret = "cargo build --token=PRIVATE_SENTINEL /private/path";
        let mut sample = snapshot(SamplePhase::Started);
        sample.workload = Workload::from_shell(secret);
        let json = serde_json::to_string(&sample).unwrap();
        assert!(!json.contains("PRIVATE_SENTINEL"));
        assert!(!json.contains("/private/path"));
        assert_eq!(sample.workload, Workload::Build);
        assert_eq!(Workload::from_shell("echo cargo build"), Workload::Unknown);
        assert_eq!(Workload::from_shell("cargo test"), Workload::Test);
        assert_eq!(Workload::from_shell("npm install"), Workload::Install);
    }

    #[tokio::test]
    async fn adapter_sends_only_snapshot_without_tools_or_main_history() {
        use crate::types::{StarMessage, ThinkingEffort};

        let _effort = crate::llm::thinking::TestEffortGuard::new(&ThinkingEffort::Max);
        let (client, seen) = recording_client(Ok(r#"{"action":"background"}"#));
        client
            .chat(
                vec![StarMessage::user("PRIVATE_MAIN_HISTORY")],
                None,
                None,
                None,
            )
            .await
            .expect("record main request");

        let mut sample = snapshot(SamplePhase::Started);
        sample.workload = Workload::from_shell("cargo build --token=PRIVATE_ARGUMENT");
        let judge = LlmRuntimeJudge::new(client.clone());
        assert_eq!(judge.assess(&sample).await, Ok(Recommendation::Background));
        assert_eq!(crate::llm::thinking::current_effort(), ThinkingEffort::Max);

        client
            .chat(
                vec![StarMessage::user("PRIVATE_MAIN_HISTORY_AFTER")],
                None,
                None,
                None,
            )
            .await
            .expect("record main request after assessment");

        let recorded = seen.lock().expect("recording lock poisoned");
        assert_eq!(recorded.len(), 3);
        assert_eq!(recorded[0].effort, Some(ThinkingEffort::Max));
        assert_eq!(recorded[1].effort, Some(ThinkingEffort::Off));
        assert_eq!(recorded[2].effort, Some(ThinkingEffort::Max));
        let request = &recorded[1];
        assert!(request.tools.is_none());
        assert_eq!(request.messages.len(), 2);
        assert_eq!(request.messages[0].role, "system");
        assert_eq!(request.messages[1].role, "user");
        let payload: serde_json::Value = serde_json::from_str(
            request.messages[1]
                .content
                .as_deref()
                .expect("snapshot body"),
        )
        .expect("structured snapshot");
        assert_eq!(payload, serde_json::to_value(sample).unwrap());
        assert_eq!(payload.as_object().unwrap().len(), 6);
        let serialized = serde_json::to_string(&request.messages).unwrap();
        for forbidden in ["PRIVATE_MAIN_HISTORY", "PRIVATE_ARGUMENT"] {
            assert!(!serialized.contains(forbidden));
        }
        for message in &request.messages {
            assert!(message.tool_calls.is_none());
            assert!(message.images.is_empty());
        }
    }

    #[tokio::test]
    async fn adapter_failure_is_sanitized_and_stops_further_sampling() {
        for (reply, failure) in [
            (Err("PRIVATE_PROVIDER_ERROR"), JudgeFailure::Unavailable),
            (Ok(r#"{"action":"kill"}"#), JudgeFailure::InvalidResponse),
        ] {
            let (client, seen) = recording_client(reply);
            let mut session = ShadowSession::new(SupervisorMode::Shadow, Some(client));
            session.sample(snapshot(SamplePhase::Started));
            let assessment = session.next().await;
            assert_eq!(assessment.recommendation, Recommendation::Wait);
            assert_eq!(assessment.failure, Some(failure));
            session.record(assessment);
            session.sample(snapshot(SamplePhase::Running));
            assert!(!session.has_pending());
            assert_eq!(seen.lock().expect("recording lock poisoned").len(), 1);
            let mut result = ToolResult::default();
            session.annotate(&mut result);
            let data = result.data.unwrap();
            assert_eq!(data["runtime_supervisor"]["applied"], false);
            assert!(!data.to_string().contains("PRIVATE_PROVIDER_ERROR"));
        }
    }

    #[test]
    fn missing_client_is_unavailable_and_off_does_not_create_an_adapter() {
        let mut unavailable = ShadowSession::new(SupervisorMode::Shadow, None);
        unavailable.sample(snapshot(SamplePhase::Started));
        assert!(!unavailable.has_pending());
        let mut result = ToolResult::default();
        unavailable.annotate(&mut result);
        let data = result.data.unwrap();
        assert_eq!(data["runtime_supervisor"]["available"], false);
        assert_eq!(data["runtime_supervisor"]["attempts"], 0);

        let (client, seen) = recording_client(Ok(r#"{"action":"background"}"#));
        let mut off = ShadowSession::new(SupervisorMode::Off, Some(client));
        off.sample(snapshot(SamplePhase::Started));
        assert!(!off.has_pending());
        assert!(seen.lock().expect("recording lock poisoned").is_empty());
        let mut result = ToolResult::default();
        off.annotate(&mut result);
        assert!(result.data.is_none());
    }
}
