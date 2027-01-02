//! 日志脱敏用的 API key 预览。
//!
//! 原先 `control_requests.rs` 与 `session.rs` 各自内联了一段按字节切片的预览
//! 逻辑（`&k[..4]` / `&k[k.len() - 4..]`）。当 key 含非 ASCII 字符（中文、
//! emoji、全角符号）且字节数大于 8 时，切点会落在多字节字符内部，触发
//! `byte index N is not a char boundary` panic，导致 worker 任务崩溃、UI 侧
//! stream 通道关闭、会话只能重启。
//!
//! 这里把两处收敛到同一实现：按**字符**计数与截取，保证任何输入都不 panic；
//! 脱敏格式保持原样（首 4 字符 + `...` + 尾 4 字符，短 key 显示 `***`）。
//! 注意：本函数只用于日志，不得用于校验或拒绝 key —— 非 ASCII key 本身可能是
//! 合法输入，这里不做任何输入约束。

/// 日志脱敏用的 API key 预览：首 4 字符 + "..." + 尾 4 字符。
/// 按字符截取，非 ASCII key 不会在字节切片上 panic；短 key 显示 "***"。
///
/// 语义：
/// - 恰好等于哨兵值 `"API_KEY_NOT_SET"`：原样返回（先于长度判断；该哨兵
///   有 15 个字符，若按长度分支先行会被截成 `API_..._SET`）；
/// - 字符数 > 8：`format!("{}...{}", 前4字符, 后4字符)`；
/// - 其它（空串、长度 ≤ 8）：`"***"`。
pub(crate) fn mask_api_key(key: &str) -> String {
    if key == "API_KEY_NOT_SET" {
        return "API_KEY_NOT_SET".to_string();
    }
    let chars: Vec<char> = key.chars().collect();
    if chars.len() > 8 {
        let head: String = chars[..4].iter().collect();
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("{}...{}", head, tail)
    } else {
        "***".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::mask_api_key;

    #[test]
    fn masks_ascii_key_head_and_tail() {
        let key = format!("{}{}", "sk-", "5af832b014224663");
        assert_eq!(mask_api_key(&key), "sk-5...4663");
    }

    #[test]
    fn masks_cjk_key_without_panicking() {
        // 5 个中文字符 = 15 字节 > 8，旧实现会在字节 4 处 panic。
        assert_eq!(mask_api_key("中文中文中文中文中文"), "中文中文...中文中文");
    }

    #[test]
    fn masks_emoji_key_without_panicking() {
        // 9 个 emoji，首尾各 4 个字符。
        assert_eq!(mask_api_key("😀😀😀😀😀😀😀😀😀"), "😀😀😀😀...😀😀😀😀");
    }

    #[test]
    fn short_or_empty_keys_are_stars() {
        assert_eq!(mask_api_key("short"), "***");
        assert_eq!(mask_api_key(""), "***");
    }

    #[test]
    fn sentinel_is_returned_verbatim() {
        assert_eq!(mask_api_key("API_KEY_NOT_SET"), "API_KEY_NOT_SET");
    }

    #[test]
    fn ascii_boundary_eight_vs_nine_chars() {
        assert_eq!(mask_api_key("abcdefgh"), "***");
        assert_eq!(mask_api_key("abcdefghi"), concat!("abcd", "...", "fghi"));
    }

    #[test]
    fn cjk_boundary_by_char_count() {
        // 8 字符（含中文字符）按字符数判定为短 key。
        assert_eq!(mask_api_key("中文abcde"), "***");
        assert_eq!(mask_api_key("中文中文abc"), "***");
        assert_eq!(mask_api_key("中文中文中文ab"), "***");
        // 9 字符：首 4 个字符 + "..." + 尾 4 个字符。
        assert_eq!(mask_api_key("中文中文中文中文a"), "中文中文...文中文a");
    }

    #[test]
    fn original_panic_input_does_not_panic() {
        // 字节数 > 8 且第 4 字节落在多字节字符中，旧实现必然 panic。
        let key = "中文中文中文中文中文中文";
        assert!(key.len() > 8);
        let masked = mask_api_key(key);
        assert_eq!(masked, "中文中文...中文中文");
    }
}
