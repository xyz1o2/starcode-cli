//! Auto Mode 模块
//!
//! 对标 Claude Code 的 Auto Mode：
//! - AI 分类器驱动的自主执行模式
//! - 两阶段分类流水线（fast + thinking）
//! - 危险权限剥离与恢复
//! - Circuit Breaker 机制
//!
//! # 接线状态（2026-11-03 更新）
//!
//! 两层都接上了：
//!
//! - **本地护栏层**：`dangerous_patterns::is_dangerous_pattern` / `is_system_path`
//!   被 `core::policy::PolicyEngine` 的 `ApprovalMode::Auto` 档位消费
//!   （`mode_auto_verdict`）。危险命令模式与系统路径写入在这里**直接拒**，
//!   不进分类器 —— 模型没有机会放行 `rm -rf /`。
//!
//! - **LLM 分类层**：[`service::AutoModeClassifier`] 是权限判定链路上的
//!   分类器 trait；[`service::LlmAutoModeClassifier`] 是走
//!   `llm::client::StarClient` 的真模型实现（复用 provider 解析与鉴权）；
//!   [`wiring::install_auto_classifier`] 在 `Agent::lazy_init` 把它装进
//!   策略引擎，对话上下文经 `core::state::GlobalState` 的
//!   `auto_mode_transcript` 槽位传给分类器。
//!
//! # 失败方向
//!
//! 分类器是**收紧**权限的闸门，不是放宽的闸门：模型不可用、超时、响应
//! 无法解析、模型自相矛盾 —— 一律退回"问人"，绝不静默放行。
//! [`service::CircuitBreakingClassifier`] 让 provider 挂掉时不会每次调用都
//! 白等一次超时。
//!
//! 分类器和本地护栏都从当前运行时策略链路接入；不存在另一套旧的直连分类实现。
pub mod dangerous_patterns;
pub mod prompts;
pub mod service;
pub mod wiring;

pub use dangerous_patterns::{
    is_catastrophic_pattern, is_dangerous_pattern, CATASTROPHIC_BASH_PATTERNS,
    DANGEROUS_PERMISSION_PATTERNS,
};
pub use service::{
    AutoModeClassifier, AutoModeClassifier as Classifier, AutoVerdict, ClassificationRequest,
    ClassifierDecision, ClassifierResult, ClassifierStage, LlmAutoModeClassifier,
};
