//! 运行期开关；工具选择由模型依据工具 schema 和路由说明完成。

/// 首轮动态上下文默认关闭，避免尚未获得代码证据时注入额外内容。
pub(crate) fn dynamic_context_first_turn_enabled() -> bool {
    bool_env_flag("STAR_DYNAMIC_CONTEXT_FIRST_TURN", false)
}

/// 为不支持标准工具调用的模型保留显式启用的 JSON 协议兼容。
pub(crate) fn json_fallback_enabled() -> bool {
    bool_env_flag("STARCODE_JSON_FALLBACK", false)
}

fn bool_env_flag(key: &str, default: bool) -> bool {
    std::env::var(key)
        .ok()
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(default)
}
