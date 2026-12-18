//! 流式停滞/空闲阈值
//!
//! 只保留真正被读取的配置。此前的 `StreamStallDetector` 状态机没有任何
//! 消费方（agent 循环直接维护 `last_event_at`/`stall_count`），已移除。

use std::time::Duration;

const DEFAULT_STALL_SECS: u64 = 10;
const DEFAULT_IDLE_SECS: u64 = 300;

/// 多久没有事件视为一次 stall。
pub(crate) fn stall_threshold() -> Duration {
    let secs = std::env::var("STAR_STREAM_STALL_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_STALL_SECS);
    Duration::from_secs(secs)
}

/// 完全无事件多久后终止请求；允许环境变量覆盖以容纳推理模型的长时间首字等待。
pub(crate) fn idle_timeout() -> Duration {
    idle_timeout_from_value(std::env::var("STAR_STREAM_IDLE_SECS").ok().as_deref())
}

/// 纯解析方便验证默认值与显式覆盖，不在测试中修改进程环境。
fn idle_timeout_from_value(value: Option<&str>) -> Duration {
    Duration::from_secs(
        value
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|seconds| *seconds > 0)
            .unwrap_or(DEFAULT_IDLE_SECS),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_default_matches_documented_five_minutes() {
        for value in [None, Some(""), Some("0"), Some("-1"), Some("invalid")] {
            assert_eq!(idle_timeout_from_value(value), Duration::from_secs(300));
        }
    }

    #[test]
    fn idle_timeout_preserves_explicit_positive_override() {
        for seconds in [1, 30, 120, 300, 600] {
            assert_eq!(
                idle_timeout_from_value(Some(&seconds.to_string())),
                Duration::from_secs(seconds)
            );
        }
    }
}
