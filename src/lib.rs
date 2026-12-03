#![allow(dead_code)]
// 不再全局 allow unused_*：这些 lint 会掩盖真实无效代码。
// 存量警告需要逐步清理；新代码不应依赖全局 lint 抑制。
pub mod agent;
pub mod commands;
pub mod core;
pub mod entry;
pub mod llm;
pub mod runtime;
pub mod tools;
pub mod types;
pub mod ui;
pub mod utils;
