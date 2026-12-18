//! 按键归一化：把终端差异收敛成统一的逻辑键。
//!
//! 这里只有纯函数，不碰终端、不碰状态机。

use super::*;

/// Normalize Shift+Tab (sent as Tab+SHIFT in some terminals) to BackTab so that
/// the debounce treats both variants as the same logical key.
#[inline]
pub(super) fn normalize_key(code: KeyCode, mods: KeyModifiers) -> (KeyCode, KeyModifiers) {
    if code == KeyCode::Tab && mods.contains(KeyModifiers::SHIFT) {
        (KeyCode::BackTab, KeyModifiers::NONE)
    } else {
        (code, mods)
    }
}
