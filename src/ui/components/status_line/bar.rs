//! 兼容层：底部状态栏的实现已收敛到父模块 `status_line`。
//!
//! 这里只保留历史路径 `status_line::bar::*` 的公开入口，避免再维护一份
//! 逐字重复的状态栏绘制代码；实现与测试都在 `status_line` 本身。

pub use super::{
    build_status_lines, processing_spinner_line, status_line_text, status_model, token_warning_line,
};
