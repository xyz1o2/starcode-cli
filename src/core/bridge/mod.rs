//! Bridge 远程配置 — 仅配置面
//!
//! WebSocket/JWT/Web UI 会话管理此前也放在本目录，但没有启动入口，属于纸面
//! 能力，已移除。`/remote status` 仍然读取 [`BridgeConfig`]。
//!
//! 真要把 bridge 接起来，先确定鉴权与 `AgentRequest`/`StreamMessage` 的映射，
//! 再实现传输层；外部 harness 当前应继续使用 `core::remote` 的文件协议。

pub mod config;

pub use config::BridgeConfig;
