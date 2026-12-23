mod abort;
mod agent_core;
mod agent_llm;
mod agent_loop;
mod agent_run;
mod agent_session;
mod agent_tool_process;
mod approval;
pub(crate) mod cache_warning;
pub mod compact;
pub(crate) mod context;
pub(crate) mod hooks;
pub mod loop_engineering;
mod message_processing;
pub mod messaging;
pub(crate) mod model_cache;
pub mod model_catalog;
mod model_fallback;
pub(crate) mod model_list;
pub(crate) mod model_switch;
pub(crate) mod nudges;
mod planner;
pub(crate) mod policies;
mod prompt_builder;
#[cfg(test)]
mod reference_guards;
pub mod reflection;
pub mod router;
pub(crate) mod sensitive_paths;
pub mod skills;
mod stream_stall;
mod streaming_executor;
pub mod subagent;
mod token_budget;
pub(crate) mod tool_executor;
mod tool_helpers;
mod tool_routing;
pub mod tools;
mod workflows;
pub mod worktree;

pub use agent_core::Agent;
pub use subagent::runner::AsyncSubagentRunner;
pub use subagent::runner::StarAgentRunner;

// Keep StarAgent public API stable for callers (main.rs uses agent::StarAgent)
pub use workflows::star_agent::StarAgent;

// 真实工具消息取值的跨模块契约测试，不扩大生产可见性。
#[cfg(test)]
pub(crate) use tool_helpers::llm_facing_content as llm_facing_content_for_tests;
