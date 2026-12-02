#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // ratatui 0.30 的 layout-cache 按「布局 + 区域」缓存 split 结果。
    // 聊天区每帧都会重算同一组约束，开启后流式输出时不再重复做布局求解。
    ratatui::layout::Layout::init_cache(std::num::NonZeroUsize::new(64).expect("nonzero"));
    starcode_cli::entry::run().await
}
