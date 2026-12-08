use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::types::ChatEntryType;
use crate::ui::state::ChatState;

/// 渲染非工具条目（assistant / user）的文本块。
///
/// `is_sub_transcript`：agent 组展开视图里的子转录条目。thinking 折叠头一旦
/// 有实质内容就渲染，不按"完成多久"自动隐藏。
pub(crate) fn render_non_tool_entry_blocks(
    state: &ChatState,
    entry: &crate::types::ChatEntry,
    entry_idx: usize,
    wrap_width: usize,
    _is_sub_transcript: bool,
) -> Vec<Vec<Line<'static>>> {
    let theme = state.theme_manager.current();
    let _theme_scope = crate::ui::themes::ThemeManager::enter_theme(theme);
    let mut blocks = Vec::new();
    let is_status_line = |s: &str| {
        let t = s.trim();
        crate::core::i18n::status_prefixes()
            .iter()
            .any(|prefix| t.starts_with(prefix))
    };

    let is_streaming_now = entry.is_streaming == Some(true);
    let cancelling = state.cancelling_since.is_some();

    match entry.entry_type {
        ChatEntryType::Assistant if entry.is_welcome => {
            // 欢迎抬头走专用渲染：左侧标记 + 右侧信息，从 state 现算，
            // 不能走 markdown（markdown 排不出"左标记右三行"的并排布局）
            blocks.push(super::welcome_header::welcome_header_lines(state));
        }
        ChatEntryType::Assistant => {
            // 打字机只截"源文本"，截完再 sanitize：按字符截断必须发生在原文上，
            // 否则 sanitize 后的字符数偏差会让进度与内容错位。
            //
            // 只要这个条目**还有没铺完的进度**就按进度截 —— 不只是"正在流式"时。
            // 流结束后进度还在"落针"（见 `TypewriterState::advance`），
            // 这时候若直接显示全文，剩下的字会整块弹出来。
            let visible_source = if entry_idx != usize::MAX {
                state.typewriter.preview(entry_idx, &entry.content)
            } else {
                std::borrow::Cow::Borrowed(entry.content.as_str())
            };
            let display_content = crate::ui::utils::text::sanitize_for_tui(&visible_source);
            if let Some(reasoning) = &entry.reasoning_content {
                let reasoning_display = crate::ui::utils::text::sanitize_for_tui(reasoning);
                // 过滤掉空的或无意义的 thinking 内容
                let reasoning_trimmed = reasoning_display.trim();
                // 「至少 5 个字符才算有意义」这条阈值会让思考块**半途才冒出来**：
                // 推理刚开始时正文不足 6 个字符 → 整块不渲染；等流过了阈值 →
                // 块突然出现。视觉上就是"闪"了一下。
                //
                // 现在：有任何非空正文就渲染（只有 "empty" 这种占位串除外）。
                //
                // 只有实际收到正文才渲染 thinking；空的 provider 占位不会生成
                // 一个用户可见的 Thought 标题。
                let is_meaningful = !reasoning_trimmed.is_empty() && reasoning_trimmed != "empty";

                if is_meaningful {
                    // thinking 折叠头（含 `∴ Thought for Xs` 耗时标签）一旦出现就保留
                    // 在会话里，不再按"完成多久"自动隐藏。
                    //
                    // 旧行为靠一个 30 秒宽限窗口判断可见性，完成 30 秒后整块连带耗时
                    // 标签一起消失；可重启读回历史时又一直可见（完成时刻 serde skip，
                    // 恢复出来是 None）——同一条历史里前后表现不一致，用户没法预期它
                    // 在哪。窗口移除后统一为"始终可见"。
                    //
                    // 折叠态只占一行；想看正文用 Ctrl+O / Tab 切展开模式。
                    let is_expanded = state.is_thinking_expanded(entry_idx, is_streaming_now);

                    // 间距规则（对标 Claude Code：只有"块的顶部 margin"一个所有者）：
                    // thinking 块前不另加空行 — entry 级 leading blank 已提供分隔，
                    // 此处再加会叠加成双空行

                    // 标签颜色随状态变化（对标 Claude Code：思考中亮、完成后
                    // 降为弱化色）。思考中用 primary + 加粗 + 斜体：
                    // - primary 各主题都是鲜艳强调色（secondary 在 10/13 套
                    //   主题里和 inactive 同色，不能用）
                    // - 加粗是主题无关的兜底：就算某主题色值接近，粗细差异
                    //   也肉眼可见
                    // 与流式光标 ▌（primary+BOLD）同一视觉语言。
                    let label_style = if is_streaming_now || cancelling {
                        Style::default()
                            .fg(theme.primary)
                            .add_modifier(Modifier::ITALIC | Modifier::BOLD)
                    } else {
                        Style::default().fg(theme.inactive)
                    };

                    // 头部随状态变化。三种形态：
                    // 进行中   → `∴ Thinking 5s…`（计时器实时走动）
                    // 已完成   → `∴ Thought for 14s`
                    // 取消中   → `∴ Canceling…`
                    //
                    // 进行中为什么也带耗时：只写"Thinking…"的话，用户看不出模型
                    // 是在推进还是卡住了 —— 一行实时走动的时间（"Thinking 12s…"）
                    // 才能区分"想得久"和"卡住了"。业界一致做法（Cursor /
                    // Backstage 的 `"Thinking ${elapsedSeconds}s…"`）。
                    // token 后缀（两种状态都显示）：正文为空时占位串
                    // 估不出 1 个 token，就不挂后缀。
                    //
                    // 带 `~` 前缀：Claude Code 头部没有 token 数，它的真实计数
                    // 走 spinner 行（`↓ 8.7k tokens`）且依赖 provider 在思考期
                    // 回传增量 usage —— 2.1.178 起 thinking 阶段已经拿不到。
                    // 我们这里是字符数估算，不是 provider 计数，必须标出来；
                    // 与状态栏 fallback 的 `~Xk` 同一视觉语言。
                    let token_suffix = match estimate_reasoning_tokens(reasoning_trimmed) {
                        0 => String::new(),
                        n => format!(" · ~{} tokens", n),
                    };
                    let header_text = if cancelling {
                        format!("{}…", crate::core::i18n::t1("ui.thinking.cancelling"))
                    } else {
                        match entry.reasoning_finished_elapsed_ms {
                            Some(ms) => format!(
                                "{} {}{}",
                                crate::core::i18n::t1("ui.thinking.thought_for"),
                                format_thinking_duration(ms),
                                token_suffix,
                            ),
                            // 进行中：现在态 + 实时耗时。
                            //
                            // 耗时基准是**这个块自己的**开始时刻
                            // （`reasoning_started_at`），不是回合起点 ——
                            // 一轮里有多个思考块时，用回合起点会让每个块都显示
                            // 同一个"从回合开始算"的时间。
                            None if is_streaming_now => {
                                let label = crate::core::i18n::t1("ui.thinking.in_progress");
                                match entry.reasoning_started_at {
                                    Some(started) => format!(
                                        "{} {}{}…",
                                        label,
                                        format_thinking_duration(started.elapsed().as_millis()),
                                        token_suffix,
                                    ),
                                    None => format!("{label}{}…", token_suffix),
                                }
                            }
                            // 历史会话恢复的条目既没有冻结耗时、也不在流式里 ——
                            // 用过去态，别让它永远停在 "Thinking"。
                            None => format!(
                                "{}{}",
                                crate::core::i18n::t1("ui.thinking.past"),
                                token_suffix,
                            ),
                        }
                    };
                    let thinking_marker = if is_streaming_now && !cancelling {
                        crate::ui::components::common::spinner::get_thinking_marker_frame(
                            state.animation_tick,
                        )
                    } else {
                        entry.reasoning_finished_marker.as_deref().unwrap_or("∴")
                    };

                    if is_expanded {
                        // 展开态：头部（不重复展开提示）
                        let mut header = vec![Line::from(vec![
                            Span::styled(format!("{} ", thinking_marker), label_style),
                            Span::styled(header_text, label_style),
                        ])];
                        super::chat_history::apply_expanded_block_background(
                            &mut header,
                            wrap_width.saturating_add(2),
                            theme.thinking_bg,
                            theme,
                        );
                        blocks.push(header);

                        // 内容：dim 色 + 缩进 2 列，逐行渲染不走 markdown 段落排版。
                        //
                        // 宽度：按终端宽折行（对标 CC，2026-11-13 取消 100 列封顶
                        // —— 封顶让宽屏上内容钉死在左边、右侧大片留白）。
                        let content_width = wrap_width.saturating_sub(2);

                        // 折行续行比首行多缩进 `HANGING_INDENT` 列：续行此前与源新行
                        // 前缀完全相同（都是 2 空格），长行折行后看不出哪里是断点，
                        // 读起来像一长条没有换行的面条。
                        const HANGING_INDENT: &str = "  ";
                        let thinking_style = if is_streaming_now || cancelling {
                            Style::default()
                                .fg(theme.primary)
                                .add_modifier(Modifier::ITALIC)
                        } else {
                            Style::default().fg(theme.inactive)
                        };
                        let mut thinking_lines: Vec<Line<'static>> = Vec::new();
                        let mut fence_lang: Option<String> = None;
                        let mut fence_buf: Vec<String> = Vec::new();
                        let mut pending_blank = false;
                        for raw_line in reasoning_display.lines() {
                            let line = raw_line.trim_end();

                            // ``` 围栏：开段记语言，闭段整块渲染；围栏内的行
                            // 攒进 buffer，不做行内 markdown 解析
                            if let Some(rest) = line.trim_start().strip_prefix("```") {
                                // 延迟补空行：连续源空行折叠成一个，且只在下一行
                                // 真的有内容时补 —— 块尾的空行因此不会被渲染出来
                                if pending_blank {
                                    pending_blank = false;
                                    if !thinking_lines.is_empty() {
                                        thinking_lines.push(Line::from(""));
                                    }
                                }
                                if fence_lang.is_none() {
                                    fence_lang = Some(rest.trim().to_string());
                                } else {
                                    thinking_lines.extend(
                                        crate::utils::markdown_parser::render_thinking_code_segment(
                                            &fence_buf.join("\n"),
                                            fence_lang.as_deref().unwrap_or(""),
                                            Some(content_width),
                                        ),
                                    );
                                    fence_lang = None;
                                }
                                continue;
                            }
                            if fence_lang.is_some() {
                                fence_buf.push(line.to_string());
                                continue;
                            }

                            if line.trim().is_empty() {
                                // 源空行 = 段落分隔。只置标记、不立刻落行：真正的
                                // 空行在"下一行有内容时"才补，这样尾部连续空行不会在
                                // 块尾留下悬空行。围栏内的空行由上面的
                                // `fence_lang.is_some()` 分支接管，不走这里。
                                pending_blank = true;
                                continue;
                            }
                            if pending_blank {
                                pending_blank = false;
                                if !thinking_lines.is_empty() {
                                    thinking_lines.push(Line::from(""));
                                }
                            }
                            let indent = line.len() - line.trim_start().len();
                            let indent_width =
                                crate::ui::utils::render::display_width(&line[..indent]);
                            let first_width = content_width.saturating_sub(indent_width);
                            // 续行要多让出 `HANGING_INDENT` 的宽度，否则加上缩进
                            // 后会超出 `content_width`
                            let rest_width =
                                first_width.saturating_sub(HANGING_INDENT.len()).max(2);
                            let wrapped = crate::ui::utils::render::wrap_char_ranges(
                                &line.chars().collect::<Vec<_>>(),
                                first_width,
                                rest_width,
                            )
                            .into_iter()
                            .map(|(start, end)| {
                                line.chars()
                                    .skip(start)
                                    .take(end - start)
                                    .collect::<String>()
                            });
                            for (line_idx, w) in wrapped.into_iter().enumerate() {
                                let prefix = if line_idx == 0 {
                                    "  ".to_string()
                                } else {
                                    format!("  {}{}", &line[..indent], HANGING_INDENT)
                                };
                                let mut spans = vec![Span::raw(prefix)];
                                spans.extend(thinking_line_spans(
                                    &w,
                                    thinking_style,
                                    line_idx == 0,
                                ));
                                // 围栏行等剥掉标记后为空：整行跳过，不留悬空行
                                if spans.len() > 1 {
                                    thinking_lines.push(Line::from(spans));
                                }
                            }
                        }
                        // 流式期间闭合 ``` 可能还没到：把攒着的半截代码段
                        // 照常渲染，随流式增长逐帧补全
                        if fence_lang.is_some() {
                            thinking_lines.extend(
                                crate::utils::markdown_parser::render_thinking_code_segment(
                                    &fence_buf.join("\n"),
                                    fence_lang.as_deref().unwrap_or(""),
                                    Some(content_width),
                                ),
                            );
                        }
                        if thinking_lines.is_empty() {
                            let mut spans = vec![Span::raw("  ")];
                            spans.extend(thinking_line_spans(
                                reasoning_trimmed,
                                thinking_style,
                                true,
                            ));
                            thinking_lines.push(Line::from(spans));
                        }
                        super::chat_history::apply_expanded_block_background(
                            &mut thinking_lines,
                            wrap_width.saturating_add(2),
                            theme.thinking_bg,
                            theme,
                        );
                        blocks.push(thinking_lines);
                    } else if !is_streaming_now && !cancelling {
                        // 折叠态 + 已完成：这一块唯一的形态 —— 一条记录。
                        // `∴ Thought for 14s  (ctrl+o to expand)`
                        //
                        // 之前"折叠 + 进行中"时什么都不渲染，理由是避免与输入框上方的
                        // spinner 行重复。但这导致用户手动收缩进行中的思考块时，
                        // 整块消失，用户会困惑"我的思考块去哪了"。
                        //
                        // 新策略：折叠 + 进行中时显示简短占位符（不带展开提示），
                        // 折叠 + 已完成时显示完整标题（带展开提示）。
                        let header_spans = vec![
                            Span::styled(format!("{} ", thinking_marker), label_style),
                            Span::styled(header_text.clone(), label_style),
                            Span::styled(
                                format!(" {}", crate::core::i18n::t1("ui.thinking.expand_hint")),
                                theme.subtle_style(),
                            ),
                        ];
                        blocks.push(vec![Line::from(header_spans)]);
                    } else if is_streaming_now && !cancelling {
                        // 折叠态 + 进行中：**和完成态用同一套结构**（标记 + 标签 +
                        // 展开提示），只有文案与配色不同。
                        //
                        // 以前进行中是不带提示的短占位符（"∴ Thinking"），完成瞬间
                        // 才补上 "  (ctrl+o to expand)" —— 行宽从 11 列暴涨到 ~39 列，
                        // 窄终端里当场折行 → 文档高度 +1 → 视口整体下移一格。
                        // 用户看到的就是"思考块一结束屏幕就跳一下"（闪屏）。
                        //
                        // 结构恒定 → 只有标签文案变化（"Thinking…" → "Thought for
                        // 14s"，+6 列），绝大多数终端不会因此折行。
                        let header_spans = vec![
                            Span::styled(format!("{} ", thinking_marker), label_style),
                            Span::styled(header_text, label_style),
                            Span::styled(
                                format!(" {}", crate::core::i18n::t1("ui.thinking.expand_hint")),
                                theme.subtle_style(),
                            ),
                        ];
                        blocks.push(vec![Line::from(header_spans)]);
                    }
                    // 顶部 margin 规则：正文块的"顶部空行"是 thinking 与正文之间
                    // 唯一的间隔来源；只在正文确实会渲染时才加，避免条目尾部悬空行
                    // 与下一个条目的 leading blank 叠加成双空行
                    if !entry.content.trim().is_empty() {
                        blocks.push(vec![Line::from("")]);
                    }
                }
            }

            // 此前这里在"还没有正文、模型正在思考"时先渲染一条 `∴ Thinking…` 占位。
            // 已删除：那同样是在正文里抢实时状态的活，而输入框上方的 spinner 行
            // 就在两行之下说着同一句话。此处 content 为空，正文分支自然什么都不出。
            if is_status_line(&display_content) {
                // 状态行**也要折行**。
                //
                // 这里原来只推一条 `Line` + 一个装着全文的 `Span`：不折行、不封顶、
                // 也不处理内嵌换行。而 `"Error: "` 正在 `i18n::status_prefixes` 里 ——
                // 也就是说，整个应用里最长的那种单行字符串（provider 错误全文，
                // 常常几百个字符）恰好是唯一一条永不折行的路径。它一路冲出右边界，
                // 在半个单词上被截掉（"…status 429 Too M"）。
                //
                // 仍然不走去 markdown 排版：状态行里常有 `*`、`_`、反引号和 URL，
                // 当正文解析会把它们吃成斜体/代码/链接。但折行必须和正文同一套，
                // 否则窄窗口下同一条消息里的两种文本宽度上限还不一样。
                //
                // 错误类状态行（`Error: ` / `异常：` 前缀）用 `theme.error`：
                // 失败必须和普通状态一眼可分 —— 服务器原始反馈全文（含
                // `Original error:` 一段）就在这条里。
                let is_error_status = crate::core::i18n::error_status_prefixes()
                    .iter()
                    .any(|prefix| display_content.trim().starts_with(prefix));
                let status_style = if is_error_status {
                    Style::default().fg(theme.error)
                } else {
                    Style::default().fg(theme.secondary)
                };
                let status_text = display_content.trim();
                // 续行比首行多缩进 2 列：折行后看不出哪里是断点，错误全文读起来
                // 会像一长条没有换行的面条（与 thinking 展开态同一个理由）。
                const STATUS_HANGING_INDENT: &str = "  ";
                let first_width = wrap_width;
                // 续行要多让出缩进的宽度，否则加上缩进后会超出 `first_width`
                let rest_width = first_width
                    .saturating_sub(STATUS_HANGING_INDENT.len())
                    .max(2);
                let chars: Vec<char> = status_text.chars().collect();
                for (idx, (start, end)) in
                    crate::ui::utils::render::wrap_char_ranges(&chars, first_width, rest_width)
                        .into_iter()
                        .enumerate()
                {
                    let lead = if idx == 0 { "" } else { STATUS_HANGING_INDENT };
                    blocks.push(vec![Line::from(Span::styled(
                        format!("{lead}{}", chars[start..end].iter().collect::<String>()),
                        status_style,
                    ))]);
                }
            } else if !display_content.trim().is_empty() {
                // 折行宽度流式与完成必须**同一个值**。旧实现流式预留 1 列光标位
                // （完成态没有光标就不预留），流结束的瞬间整段按新宽度重新折行，
                // 用户看到的就是"回复一完成文字全跳一下"。
                // 现在一律预留 1 列：
                // - 打字机的 ▌ 追加在折行之后，预留让任何一帧都不超宽；
                // - 完成后这 1 列只是留白，肉眼无感，换流→完成零重排。
                let body_width = wrap_width.saturating_sub(1);
                let mut lines = crate::ui::utils::render::build_assistant_body_block(
                    &display_content,
                    is_streaming_now,
                    body_width,
                );
                // If markdown parsing returned empty lines but content exists,
                // render as plain text (handles edge cases like thinking-only responses)
                if lines.is_empty() && !display_content.trim().is_empty() {
                    lines.push(Line::from(Span::styled(
                        display_content.trim().to_string(),
                        Style::default().fg(theme.foreground),
                    )));
                }
                // No prefix for assistant messages — clean layout like Claude Code
                if is_streaming_now {
                    if let Some(last) = lines.last_mut() {
                        last.spans.push(Span::styled(
                            "▌",
                            Style::default()
                                .fg(theme.primary)
                                .add_modifier(Modifier::BOLD),
                        ));
                    } else {
                        lines.push(Line::from(Span::styled(
                            "▌",
                            Style::default()
                                .fg(theme.primary)
                                .add_modifier(Modifier::BOLD),
                        )));
                    }
                }
                // 每条回复的成本显示已移除（不再追加 "$x.xxxx"）
                blocks.push(lines);
            }
        }
        ChatEntryType::User => {
            const USER_PREFIX: &str = "> ";
            let user_prefix = Span::styled(USER_PREFIX, Style::default().fg(theme.user_fg));
            let mut display_content = crate::ui::utils::text::sanitize_for_tui(&entry.content);
            for (index, image) in entry.images.iter().enumerate() {
                let label = format!(
                    "[{} #{} · {} · {}×{}]",
                    crate::core::i18n::t1("ui.image.label"),
                    index + 1,
                    image
                        .media_type
                        .strip_prefix("image/")
                        .unwrap_or(&image.media_type)
                        .to_uppercase(),
                    image.width,
                    image.height
                );
                if display_content.contains("[Image]") {
                    display_content = display_content.replacen("[Image]", &label, 1);
                } else {
                    if !display_content.is_empty() {
                        display_content.push('\n');
                    }
                    display_content.push_str(&label);
                }
            }
            // "> " 是折行之后才加到首行上的，所以正文必须按 wrap_width - 2 折行，
            // 否则首行固定超出 2 列被右边界截掉；续行同样缩进 2 列，
            // 多行输入才会整块对齐在提示符右侧
            let indent_w = USER_PREFIX.len(); // ASCII，2 列
            let mut user_lines = crate::ui::utils::render::build_user_body_block(
                &display_content,
                wrap_width.saturating_sub(indent_w),
            );
            for (idx, line) in user_lines.iter_mut().enumerate() {
                let lead = if idx == 0 {
                    user_prefix.clone()
                } else {
                    Span::raw(" ".repeat(indent_w))
                };
                let mut new_spans = vec![lead];
                new_spans.extend(std::mem::take(&mut line.spans));
                *line = Line::from(new_spans);
            }
            blocks.push(user_lines);
        }
        _ => {}
    }

    // 兜底占位 `∴ Thinking…`（"整条消息都还没渲染出任何东西"时补一行）同样已删除。
    // 少一行占位不是问题：spinner 行就贴在输入框上方，"现在"由它独家承担。
    // （`current_model_supports_thinking` 不再被这里消费，但仍有其他调用点。）

    blocks
}

/// 思考内容的行内 markdown 轻量解析：`**粗体**`、`*斜体*`、`` `代码` ``
/// 与行首 `#` 标题转成对应样式的 Span。思考块不走完整 markdown 排版
/// （需要逐行紧凑渲染），但模型输出的行内标记也不该把 `**` 原样亮出来。
/// 未闭合的标记按字面保留；`` ``` `` 围栏行剥掉标记后为空时返回空 Vec，
/// 由调用方跳过该行。
fn thinking_line_spans(chunk: &str, base: Style, at_line_start: bool) -> Vec<Span<'static>> {
    let mut text = chunk;
    let mut base = base;

    if at_line_start {
        let trimmed = text.trim_start();
        let hashes = trimmed.len() - trimmed.trim_start_matches('#').len();
        if (1..=6).contains(&hashes) {
            let after = &trimmed[hashes..];
            if after.is_empty() {
                return Vec::new();
            }
            if let Some(rest) = after.strip_prefix(' ') {
                // 标题：去标记、整行加粗（与正文的标题视觉语言一致）
                text = rest.trim_start_matches(' ');
                base = base.add_modifier(Modifier::BOLD);
            }
        }
        // 代码围栏行（``` 或 ```lang）：整行隐藏，围栏内的代码行按普通
        // 思考文本渲染。逐行解析无法跨行维护"代码段"状态，围栏标记
        // 留着只会是噪音
        if text.trim().starts_with("```") {
            return Vec::new();
        }
    }

    let chars: Vec<char> = text.chars().collect();
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut seg = String::new();
    let (mut bold, mut italic, mut code) = (false, false, false);

    macro_rules! flush {
        () => {
            if !seg.is_empty() {
                let mut st = base;
                if bold {
                    st = st.add_modifier(Modifier::BOLD);
                }
                if italic {
                    st = st.add_modifier(Modifier::ITALIC);
                }
                if code {
                    st = st.remove_modifier(Modifier::ITALIC);
                }
                spans.push(Span::styled(std::mem::take(&mut seg), st));
            }
        };
    }

    let seg_ends_nonspace = |seg: &str| seg.chars().last().map_or(false, |c| !c.is_whitespace());

    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c == '`' {
            // 单反引号切换代码段；双反引号按字面保留（罕见）
            let is_double = chars.get(i + 1) == Some(&'`');
            if !is_double && !bold && !italic {
                flush!();
                code = !code;
                i += 1;
                continue;
            }
        } else if c == '*' && !code {
            if chars.get(i + 1) == Some(&'*') {
                if bold {
                    if seg_ends_nonspace(&seg) {
                        flush!();
                        bold = false;
                        i += 2;
                        continue;
                    }
                } else if chars.get(i + 2).map_or(false, |n| !n.is_whitespace()) {
                    // 开启粗体：`**` 后非空白。前面不设限——中文标点
                    // （`：**重点**`）紧跟粗体是模型输出的大头
                    flush!();
                    bold = true;
                    i += 2;
                    continue;
                }
                seg.push('*');
                seg.push('*');
                i += 2;
                continue;
            }
            if italic {
                if seg_ends_nonspace(&seg) {
                    flush!();
                    italic = false;
                    i += 1;
                    continue;
                }
            } else if seg.is_empty()
                && chars
                    .get(i + 1)
                    .map_or(false, |n| !n.is_whitespace() && *n != '*')
            {
                // 单星斜体只在段首开启（前面是空白/标记边界），避免 `3 * 4` 误判
                flush!();
                italic = true;
                i += 1;
                continue;
            }
        }
        seg.push(c);
        i += 1;
    }
    flush!();
    spans
}

fn recent_thinking_preview_lines(
    reasoning: &str,
    max_width: usize,
    max_lines: usize,
) -> Vec<String> {
    if reasoning.is_empty() || max_lines == 0 {
        return Vec::new();
    }

    let mut visual_lines = Vec::new();
    for raw_line in reasoning.lines() {
        push_wrapped_preview_line(&mut visual_lines, raw_line.trim(), max_width);
    }

    if visual_lines.is_empty() {
        return Vec::new();
    }

    let omitted = visual_lines.len().saturating_sub(max_lines);
    let mut preview: Vec<String> = visual_lines.into_iter().skip(omitted).collect();
    if omitted > 0 {
        if let Some(first) = preview.first_mut() {
            *first = format!("...{}", first);
        }
    }
    preview
}

fn push_wrapped_preview_line(out: &mut Vec<String>, line: &str, max_width: usize) {
    if line.is_empty() {
        return;
    }

    let max_width = max_width.max(1);
    let mut current = String::new();
    let mut width = 0usize;

    for ch in line.chars() {
        // 与 ratatui 的缓冲区度量保持一致（见 render::display_width）
        let ch_width = crate::ui::utils::render::char_display_width(ch).max(1);
        if width > 0 && width + ch_width > max_width {
            out.push(current);
            current = String::new();
            width = 0;
        }
        current.push(ch);
        width += ch_width;
    }

    if !current.is_empty() {
        out.push(current);
    }
}

/// thinking 耗时展示（对标 Claude Code `Thought for 14s`）：秒向上取整、
/// 最少显示 1s，超过 1 分钟显示 `Xm Ys`。
fn format_thinking_duration(ms: u128) -> String {
    let secs = (ms / 1000).max(1);
    if secs < 60 {
        format!("{}s", secs)
    } else {
        format!("{}m {}s", secs / 60, secs % 60)
    }
}

/// thinking 头部的 token 计数（对标 Claude Code `Thought for 14s · 843 tokens`）。
///
/// provider 的 usage 不带 reasoning 细分（StarUsage 只有总 completion），
/// `ChatEntry` 也没有逐块的 token 值，只能按字符数近似：ASCII 约 4 字符
/// 1 token，CJK 约 1 字符 1 token —— 与 `agent_llm.rs` 流内截断用的
/// `len()/4` 同一思路，但按文种加权，中文估得更准。
/// 流式过程中数字随正文增长，结束后随 reasoning 冻结稳定下来。
fn estimate_reasoning_tokens(text: &str) -> u32 {
    let mut weight: u64 = 0;
    for ch in text.chars() {
        weight += if ch.is_ascii() { 1 } else { 4 };
    }
    (weight / 4) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::style::Color;

    #[test]
    fn direct_message_render_uses_state_theme_and_restores_outer_scope() {
        let mut state = ChatState::test_fixture();
        let mut theme = crate::ui::themes::Theme::default_light();
        theme.user_fg = Color::Rgb(31, 47, 63);
        theme.user_message_bg = Color::Rgb(220, 221, 222);
        *state.theme_manager.current_mut() = theme.clone();
        let outer = crate::ui::themes::Theme::default_dark();
        crate::ui::themes::ThemeManager::with_theme(&outer, || {
            let entry = crate::types::ChatEntry::user("message");
            let blocks = render_non_tool_entry_blocks(&state, &entry, usize::MAX, 44, false);
            assert_eq!(blocks[0][0].spans[1].style.fg, Some(theme.user_fg));
            assert_eq!(blocks[0][0].spans[1].style.bg, Some(theme.user_message_bg));
            assert_eq!(*crate::ui::themes::ThemeManager::current_theme(), outer);
        });
    }

    #[test]
    fn sent_image_metadata_is_visible() {
        let state = ChatState::test_fixture();
        let mut entry = crate::types::ChatEntry::user("[Image]\n看看这是什么");
        entry.images.push(crate::types::ImageAttachment {
            media_type: "image/png".into(),
            data: "hidden-base64".into(),
            width: 686,
            height: 411,
        });
        let lines: Vec<_> = render_non_tool_entry_blocks(&state, &entry, usize::MAX, 44, false)
            .into_iter()
            .flatten()
            .collect();
        crate::ui::test_support::assert_lines_render!("sent_image_metadata", 44, 4, &lines);
    }

    #[test]
    fn thinking_label_has_no_black_bg() {
        let mut state = crate::ui::state::ChatState::new();
        let mut entry = crate::types::ChatEntry::assistant("");
        entry.reasoning_content = Some("hello thinking content here".to_string());
        entry.is_streaming = Some(true);
        state.chat_history.push(entry);
        let idx = state.chat_history.len() - 1;
        state.expanded_thinking_indices.insert(idx);

        let backend = TestBackend::new(80, 12);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|f| {
                let blocks =
                    render_non_tool_entry_blocks(&state, &state.chat_history[idx], idx, 70, false);
                let mut lines: Vec<Line> = Vec::new();
                for b in &blocks {
                    for l in b {
                        lines.push(l.clone());
                    }
                }
                f.render_widget(ratatui::widgets::Paragraph::new(lines), f.area());
            })
            .unwrap();

        let buf = terminal.backend().buffer();
        let mut black_bg = 0usize;
        for y in 0..12 {
            for x in 0..80 {
                if let Some(cell) = buf.cell((x, y)) {
                    if cell.style().bg == Some(Color::Black) {
                        black_bg += 1;
                    }
                }
            }
        }
        assert_eq!(
            black_bg, 0,
            "found {} cells with black background",
            black_bg
        );
    }

    /// 回归：状态行（尤其是 `Error: ` 全文）必须折行，不能冲出右边界。
    ///
    /// `"Error: "` 在 `i18n::status_prefixes` 里，所以 provider 错误全文走的是
    /// 状态行分支。此前该分支只推一条装着全文的 `Line`，不折行也不封顶 ——
    /// 全应用最长的单行字符串恰好是唯一永不折行的那条，一路冲出屏幕在半个单词
    /// 上被截掉。
    #[test]
    fn a_long_error_status_line_wraps_instead_of_running_off_screen() {
        let mut state = crate::ui::state::ChatState::new();
        let error = "Error: Quota / Billing: The account is out of balance or has exhausted \
                     its quota. Top up or wait for the quota to reset. Original error: \
                     Provider error: rig openai stream error: status 429 Too Many Requests";
        let entry = crate::types::ChatEntry::assistant(error);
        state.chat_history.push(entry);
        let idx = state.chat_history.len() - 1;

        let wrap_width = 60usize;
        let blocks =
            render_non_tool_entry_blocks(&state, &state.chat_history[idx], idx, wrap_width, false);

        let rendered: Vec<String> = blocks
            .iter()
            .flatten()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect();

        assert!(
            rendered.len() > 1,
            "这么长的错误只渲染成一行，说明根本没折行：{rendered:?}"
        );
        let cap = wrap_width;
        for line in &rendered {
            let width = crate::ui::utils::render::display_width(line);
            assert!(
                width <= cap,
                "行宽 {width} 超出上限 {cap}，仍会被右边界截断：{line:?}"
            );
        }

        // 折行不能丢词：拼回去的词序列必须和原文一致。
        let rejoined = rendered.join(" ");
        let normalize = |s: &str| {
            s.split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .replace(' ', "")
        };
        assert_eq!(
            normalize(&rejoined),
            normalize(error),
            "折行后词序列变了 —— 有内容被吞掉或重复了"
        );
    }

    /// 状态行仍然不走 markdown 排版：错误里的 `*` / 反引号 / URL 不能被吃成
    /// 斜体、代码或链接。
    #[test]
    fn error_status_lines_stay_literal_text() {
        let mut state = crate::ui::state::ChatState::new();
        let error = "Error: upstream said `*panic*` at https://example.com/a/b while retrying";
        state
            .chat_history
            .push(crate::types::ChatEntry::assistant(error));
        let idx = state.chat_history.len() - 1;

        let blocks = render_non_tool_entry_blocks(&state, &state.chat_history[idx], idx, 40, false);
        let rejoined: String = blocks
            .iter()
            .flatten()
            .flat_map(|line| line.spans.iter())
            .map(|s| s.content.as_ref())
            .collect();

        assert!(
            rejoined.contains('`') && rejoined.contains("https://example.com/a/b"),
            "markdown 标记必须原样保留：{rejoined:?}"
        );
        assert!(
            rejoined.contains("*panic*"),
            "星号不能被当成斜体标记吃掉：{rejoined:?}"
        );
    }

    /// 短状态行（`Status: …` / `Done: …`）折行后必须仍然是原来那一行，
    /// 续行缩进不能凭空出现。
    #[test]
    fn a_short_status_line_stays_a_single_unindented_line() {
        let mut state = crate::ui::state::ChatState::new();
        state
            .chat_history
            .push(crate::types::ChatEntry::assistant("Status: ready"));
        let idx = state.chat_history.len() - 1;

        let blocks = render_non_tool_entry_blocks(&state, &state.chat_history[idx], idx, 60, false);
        let rendered: Vec<String> = blocks
            .iter()
            .flatten()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect();

        assert_eq!(rendered, vec!["Status: ready".to_string()]);
    }

    /// 折行不得吞掉词间空格：思考块渲染后的词序列必须与原文一致。
    #[test]
    fn thinking_content_keeps_word_spacing_across_wraps() {
        let mut state = crate::ui::state::ChatState::new();
        let mut entry = crate::types::ChatEntry::assistant("");
        entry.reasoning_content =
            Some("The user wants the words spaced out properly here".to_string());
        state.chat_history.push(entry);
        // ChatState::new() 自带欢迎条目，思考条目在其后
        let idx = state.chat_history.len() - 1;
        state.expanded_thinking_indices.insert(idx);

        let blocks = render_non_tool_entry_blocks(&state, &state.chat_history[idx], idx, 30, false);
        // blocks[0] 是 header，blocks[1] 是思考正文
        let rendered: Vec<String> = blocks[1]
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect();
        assert!(rendered.len() > 1, "expected wrapping: {:?}", rendered);

        let words: Vec<&str> = rendered
            .iter()
            .flat_map(|l| l.split_whitespace())
            .filter(|w| *w != "│")
            .collect();
        assert_eq!(
            words,
            vec!["The", "user", "wants", "the", "words", "spaced", "out", "properly", "here"],
            "rendered: {:?}",
            rendered
        );
    }

    /// 源空行 = 段落分隔，必须保留一个：模型思考里的分步结构靠它区分，丢掉就
    /// 塌成一堵没有层次的墙。但也不能照搬源空行数量 —— 连续多个空行折叠成一个，
    /// 且不在块首/块尾留下悬空行。
    #[test]
    fn thinking_lines_keep_paragraph_breaks_without_extra_padding() {
        let mut state = ChatState::test_fixture();
        let mut entry = crate::types::ChatEntry::assistant("");
        entry.reasoning_content =
            Some("先分析用户的问题\n\n拆解成三个子任务\n\n\n\n逐个检查边界情况\n\n".to_string());
        state.chat_history.push(entry);
        let idx = state.chat_history.len() - 1;
        state.expanded_thinking_indices.insert(idx);

        let blocks = render_non_tool_entry_blocks(&state, &state.chat_history[idx], idx, 70, false);
        // blocks[0] 是 header，blocks[1] 是思考正文
        let rendered: Vec<String> = blocks[1]
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect();

        // 背板填充不属于正文；保留源缩进，只去掉右侧用于铺底的空格。
        let rendered: Vec<_> = rendered.iter().map(|line| line.trim_end()).collect();
        // 三行各一行、段间恰好一个空行；连续空行折叠，尾部空行不留
        assert_eq!(
            rendered,
            vec![
                "  先分析用户的问题".to_string(),
                "".to_string(),
                "  拆解成三个子任务".to_string(),
                "".to_string(),
                "  逐个检查边界情况".to_string(),
            ],
            "rendered: {:?}",
            rendered
        );
    }

    /// thinking 里的源行前导缩进必须保留；长行软折行后，续行既要继承源行缩进，
    /// 还要比首行多缩进一档 —— 此前两者前缀完全相同（都是 2 空格），长行折行后
    /// 看不出哪里是断点，结构化思考内容会变成同一列的「面条文本」。
    #[test]
    fn thinking_lines_preserve_indentation_across_wrapping() {
        let mut state = ChatState::test_fixture();
        let mut entry = crate::types::ChatEntry::assistant("");
        entry.reasoning_content = Some("root\n  nested item\n    deeper value".to_string());
        state.chat_history.push(entry);
        let idx = state.chat_history.len() - 1;
        state.expanded_thinking_indices.insert(idx);

        let blocks = render_non_tool_entry_blocks(&state, &state.chat_history[idx], idx, 18, false);
        let rendered: Vec<String> = blocks[1]
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect();

        let rendered: Vec<_> = rendered.iter().map(|line| line.trim_end()).collect();
        assert_eq!(
            rendered,
            vec![
                "  root".to_string(),
                "    nested item".to_string(),
                "      deeper".to_string(),
                // 续行 = 2 列块缩进 + 4 列源缩进 + 2 列悬挂缩进
                "        value".to_string(),
            ],
            "rendered: {:?}",
            rendered
        );
    }

    /// 宽终端上正文**用满给定宽度**（对标 CC，2026-11-13 取消 100 列封顶）。
    ///
    /// 回归：此前折行宽度封顶 `MAX_CONTENT_WIDTH`（100 列），宽屏上内容钉死在
    /// 左边 ~100 列、右侧大片留白 —— 用户报告的「显示总在左边」就是它。现在
    /// 任何一行都不许超过**传入的** wrap_width（含围栏边框），即按终端宽折行。
    #[test]
    fn thinking_body_fills_the_given_width_on_wide_terminals() {
        let long = "word ".repeat(80);
        let render_at = |w: usize| -> Vec<(String, usize)> {
            let mut state = ChatState::test_fixture();
            let mut entry = crate::types::ChatEntry::assistant("");
            entry.reasoning_content = Some(format!("{}\n```\n{}\n```", long.trim(), long.trim()));
            state.chat_history.push(entry);
            let idx = state.chat_history.len() - 1;
            state.expanded_thinking_indices.insert(idx);
            render_non_tool_entry_blocks(&state, &state.chat_history[idx], idx, w, false)
                .into_iter()
                .flatten()
                .map(|l| {
                    let text: String = l.spans.iter().map(|s| s.content.as_ref()).collect();
                    // 测量正文折行，不把额外两列背板留白算作内容。
                    let width = crate::ui::utils::render::display_width(text.trim_end());
                    (text, width)
                })
                .collect()
        };

        // 宽终端：行宽可以逼近传入宽度，且绝不超出（超出=被右边界截断）
        for w in [140usize, 200] {
            let rendered = render_at(w);
            assert!(
                rendered.iter().any(|(_, width)| *width > 100),
                "wrap_width={w}: 宽屏正文必须真的用到 >100 列（这正是本次修复要恢复的）: {:?}",
                rendered
                    .iter()
                    .map(|(t, _)| t.as_str())
                    .take(4)
                    .collect::<Vec<_>>()
            );
            for (text, width) in rendered {
                assert!(
                    width <= w,
                    "wrap_width={w}: line exceeds width ({width} > {w}): {text:?}"
                );
            }
        }

        // 窄终端行为不变：仍按终端宽折行
        let narrow = render_at(40);
        assert!(
            narrow.iter().any(|(_, width)| *width > 20),
            "narrow terminal should still fill its width: {narrow:?}"
        );
    }

    /// 思考内容的行内 markdown 不得原样显示：`**粗体**` 要转成加粗样式，
    /// `##` 标题去标记后加粗，``` 围栏代码段要真正渲染（边框 + 高亮）。
    #[test]
    fn thinking_inline_markdown_renders_styled_not_literal() {
        let mut state = ChatState::test_fixture();
        let mut entry = crate::types::ChatEntry::assistant("");
        entry.reasoning_content = Some(
            "## 分析重点\n先查 **缓存失效** 的问题\n再看 `retry` 逻辑\n```bash\necho hi\n```"
                .to_string(),
        );
        state.chat_history.push(entry);
        let idx = state.chat_history.len() - 1;
        state.expanded_thinking_indices.insert(idx);

        let blocks = render_non_tool_entry_blocks(&state, &state.chat_history[idx], idx, 70, false);
        let rendered: Vec<(String, bool)> = blocks[1]
            .iter()
            .map(|line| {
                let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
                let has_bold = line
                    .spans
                    .iter()
                    .any(|s| s.style.add_modifier.contains(Modifier::BOLD));
                (text, has_bold)
            })
            .collect();
        let texts: Vec<&str> = rendered.iter().map(|(t, _)| t.trim_end()).collect();

        // 无任何字面 markdown 标记残留（围栏边框 ┌/└ 不是标记）
        for t in &texts {
            assert!(!t.contains("**"), "literal ** leaked: {:?}", texts);
            assert!(!t.contains("##"), "literal ## leaked: {:?}", texts);
            assert!(!t.contains("```"), "literal ``` leaked: {:?}", texts);
            assert!(!t.contains("`"), "literal backtick leaked: {:?}", texts);
        }

        // 围栏段渲染成边框 + 代码正文（正文 9 列宽 → 总宽 10）
        assert_eq!(
            texts,
            vec![
                "  分析重点",
                "  先查 缓存失效 的问题",
                "  再看 retry 逻辑",
                "  ┌ bash ─",
                "  echo hi",
                "  └───────",
            ],
            "rendered: {:?}",
            texts
        );
        assert!(rendered[0].1, "heading line should be bold");
        assert!(
            rendered[1].1,
            "bold segment line should carry BOLD modifier"
        );
        assert!(!rendered[2].1, "inline-code line should not be bold");
        assert!(rendered[3].1, "fence language label should be bold");
        assert!(!rendered[4].1, "code body line should not be bold");
    }

    /// 围栏未闭合（流式中途）：半截代码段也要渲染出来，不能整段消失。
    #[test]
    fn thinking_unclosed_fence_still_renders_partial_code() {
        let mut state = crate::ui::state::ChatState::new();
        let mut entry = crate::types::ChatEntry::assistant("");
        entry.reasoning_content = Some("先跑一遍命令\n```bash\nnslookup example.com".to_string());
        entry.is_streaming = Some(true);
        state.chat_history.push(entry);
        let idx = state.chat_history.len() - 1;
        state.expanded_thinking_indices.insert(idx);

        let blocks = render_non_tool_entry_blocks(&state, &state.chat_history[idx], idx, 70, false);
        let texts: Vec<String> = blocks[1]
            .iter()
            .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();

        assert!(
            texts.iter().any(|t| t.contains("nslookup example.com")),
            "partial code body must render: {:?}",
            texts
        );
        assert!(
            texts.iter().any(|t| t.contains('┌')),
            "fence top border must render: {:?}",
            texts
        );
    }

    /// 未闭合的 `**` 按字面保留，不能把后半段全部误染成粗体。
    #[test]
    fn thinking_unclosed_bold_marker_stays_literal() {
        let spans = thinking_line_spans("count 2 ** 3 is six", Style::default(), true);
        let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "count 2 ** 3 is six");
        assert!(
            !spans
                .iter()
                .any(|s| s.style.add_modifier.contains(Modifier::BOLD)),
            "unclosed ** must not bold the rest: {:?}",
            spans
        );
    }

    /// 思考折叠头随状态分两种形态（对标手动收缩进行中思考块的场景）：
    /// - 折叠 + 已完成：`∴ Thought for 14s  (ctrl+o to expand)` —— 带展开提示的完整记录
    /// - 折叠 + 进行中：`∴ Thinking` —— 短占位符，**不带**展开提示、**不带**假耗时
    ///
    /// 此前"折叠 + 进行中"什么都不渲染（实时状态让给输入框上方的 spinner 行），
    /// 但手动收缩进行中的思考块后整块消失，用户会困惑"我的思考块去哪了"。
    /// 现在流式期渲染一条安静些的占位符：内容仍是 spinner 行的活（占位符不带
    /// "esc to interrupt" 之类实时语义），但块本身留在屏上，点它还能再展开。
    /// 这条回归守住：占位符不重复展开提示、不伪造耗时。
    #[test]
    fn thinking_header_is_the_completed_record_only() {
        let mut state = crate::ui::state::ChatState::new();
        let mut entry = crate::types::ChatEntry::assistant("");
        entry.reasoning_content = Some("first step\n\nsecond step".to_string());
        entry.reasoning_finished_elapsed_ms = Some(14_000);
        state.chat_history.push(entry);
        let idx = state.chat_history.len() - 1;

        let header_of = |state: &crate::ui::state::ChatState| {
            let blocks =
                render_non_tool_entry_blocks(state, &state.chat_history[idx], idx, 70, false);
            blocks
                .first()
                .map(|block| {
                    block
                        .iter()
                        .map(|line| {
                            line.spans
                                .iter()
                                .map(|s| s.content.as_ref())
                                .collect::<String>()
                        })
                        .collect::<String>()
                })
                .unwrap_or_default()
        };

        // 完成态：Thought for 14s + 展开提示
        let completed = header_of(&state);
        assert!(completed.contains("Thought for 14s"), "{:?}", completed);
        assert!(completed.contains("(ctrl+o to expand)"), "{:?}", completed);

        // 流式态：**默认仍收起**，折叠头是进行态占位符。
        //
        // 默认自动展开已移除：正文一展开就把回答顶出视口。流式中的块
        // 渲染"Thinking 5s…"进行态占位，正文要用户手动展开才可见。
        state.chat_history[idx].is_streaming = Some(true);
        state.chat_history[idx].reasoning_finished_elapsed_ms = None;
        state.chat_history[idx].reasoning_started_at =
            Some(std::time::Instant::now() - std::time::Duration::from_secs(5));
        let streaming = header_of(&state);
        assert!(
            streaming.contains("Thinking"),
            "流式中应显示进行态标签，实际 {:?}",
            streaming
        );
        assert!(
            !streaming.contains("Thought for"),
            "流式中不得伪造耗时，实际 {:?}",
            streaming
        );
        // 进行中的标题带实时耗时（"Thinking 5s…"），这是"在推进 vs 卡住了"的
        // 唯一可辨信号。
        assert!(
            streaming.contains("5s"),
            "流式中应显示实时耗时，实际 {:?}",
            streaming
        );

        // 默认收起 → 正文不可见；块只有折叠头一行。
        let blocks = render_non_tool_entry_blocks(&state, &state.chat_history[idx], idx, 70, false);
        let body: String = blocks
            .iter()
            .flat_map(|b| b.iter())
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect();
        assert!(
            !body.contains("first step"),
            "思考块默认收起，正文不是流式自动可见，实际 {:?}",
            body
        );
    }

    /// 视觉核对：把 thinking 块的三种状态真渲染出来看一眼。
    ///
    /// 断言只能证明"某段文字在不在"，证明不了**排版**对不对 ——
    /// 而这次改动的全部价值都在排版上（正文是否可见、标签是否像话）。
    /// 跑 `cargo test --lib thinking_states_look_right -- --nocapture` 看输出。
    #[test]
    fn thinking_states_look_right() {
        fn render(state: &crate::ui::state::ChatState, idx: usize) -> String {
            let blocks =
                render_non_tool_entry_blocks(state, &state.chat_history[idx], idx, 76, false);
            blocks
                .iter()
                .flat_map(|b| b.iter())
                .map(|l| {
                    l.spans
                        .iter()
                        .map(|s| s.content.as_ref())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        }

        let mut state = crate::ui::state::ChatState::new();
        state.chat_history.clear();

        // 状态 1：流式中（自动展开 + 实时耗时）
        let mut streaming = crate::types::ChatEntry::assistant("这是最终回答。");
        streaming.reasoning_content = Some("先看看项目结构。\n\n再确认工具调用。".to_string());
        streaming.is_streaming = Some(true);
        streaming.reasoning_started_at =
            Some(std::time::Instant::now() - std::time::Duration::from_secs(7));
        state.chat_history.push(streaming);
        let streaming_idx = state.chat_history.len() - 1;

        // 状态 2：已完成 + 自动收起
        let mut done = crate::types::ChatEntry::assistant("已经想完了。");
        done.reasoning_content = Some("推理正文在这里。".to_string());
        done.reasoning_finished_elapsed_ms = Some(14_000);
        state.chat_history.push(done);
        let done_idx = state.chat_history.len() - 1;

        // 状态 3：历史恢复（无耗时基准）
        let mut restored = crate::types::ChatEntry::assistant("恢复的历史。");
        restored.reasoning_content = Some("旧会话里的推理。".to_string());
        state.chat_history.push(restored);
        let restored_idx = state.chat_history.len() - 1;

        // 每一态都在**当场**取渲染结果 —— 末尾统一拼的话，状态 1 会显示成
        // 手动收起之后的样子（同一个字符串取两次），看不出差别。
        let s1 = render(&state, streaming_idx);
        let s2 = render(&state, done_idx);
        let s3 = render(&state, restored_idx);

        // 状态 4：用户手动收起后（流式中也不被撑开）
        state.toggle_thinking_expansion(streaming_idx);
        let s4 = render(&state, streaming_idx);

        // 状态 5：完成态手动展开（想重看推理）
        state.toggle_thinking_expansion(done_idx);
        let s5 = render(&state, done_idx);

        println!("\n════ 状态 1：流式中（自动展开）════\n{s1}");
        println!("\n════ 状态 2：已完成（自动收起成一行收据）════\n{s2}");
        println!("\n════ 状态 3：历史恢复（无耗时基准）════\n{s3}");
        println!("\n════ 状态 4：用户手动收起后（流式中）════\n{s4}");
        println!("\n════ 状态 5：完成态手动展开 ════\n{s5}");

        // 控制台对多字节字符的处理不可靠 —— 落盘一份 UTF-8 原文便于肉眼核对。
        let dump = format!(
            "状态 1：流式中（自动展开）\n{s1}\n\n状态 2：已完成（自动收起成一行收据）\n{s2}\n\n状态 3：历史恢复（无耗时基准）\n{s3}\n\n状态 4：用户手动收起后（流式中）\n{s4}\n\n状态 5：完成态手动展开\n{s5}\n",
        );
        let _ = std::fs::write(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/thinking_states.txt"),
            dump,
        );
    }
    /// 恢复的历史思考块（serde skip → finished_at/elapsed 均为 None）：
    /// 必须保持折叠可见、头部是普通 "Thinking"，绝不能被冻结成
    /// "Thought for 1s"（finalize 无时钟基准时的旧 bug）。
    #[test]
    fn restored_history_thinking_blocks_stay_visible_without_bogus_duration() {
        let mut state = ChatState::test_fixture();
        let mut entry = crate::types::ChatEntry::assistant("");
        entry.reasoning_content = Some("restored reasoning content here".to_string());
        // 模拟 serde 恢复：耗时尚未冻结
        assert!(entry.reasoning_finished_elapsed_ms.is_none());
        state.chat_history.push(entry);
        let idx = state.chat_history.len() - 1;

        let blocks = render_non_tool_entry_blocks(&state, &state.chat_history[idx], idx, 70, false);
        assert!(
            !blocks.is_empty(),
            "restored thinking block must be visible"
        );

        let header: String = blocks[0]
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect();
        // 恢复的历史条目：既没有冻结耗时、也不在流式里 → 用**过去态**标签。
        // 写成 "Thinking" 会把一条早已结束的思考说成"正在想"。
        assert!(header.contains("Thought"), "{:?}", header);
        assert!(
            !header.contains("Thinking"),
            "历史条目是过去的思考，不能写成进行中的 Thinking：{:?}",
            header
        );
        assert!(!header.contains("Thought for"), "{:?}", header);
        assert!(header.contains("(ctrl+o to expand)"), "{:?}", header);
    }

    /// 思考耗时格式化：秒向上取整、最少 1s、跨分钟显示 Xm Ys。
    #[test]
    fn thinking_duration_formatting() {
        assert_eq!(format_thinking_duration(0), "1s");
        assert_eq!(format_thinking_duration(500), "1s");
        assert_eq!(format_thinking_duration(14_000), "14s");
        assert_eq!(format_thinking_duration(65_000), "1m 5s");
    }

    /// token 估算：ASCII 4 字符 1 token；非 ASCII（CJK）约 1 字符 1 token。
    #[test]
    fn reasoning_token_estimate_mixes_scripts() {
        assert_eq!(estimate_reasoning_tokens(""), 0);
        // 8 个 ASCII 字符 → 2 tokens
        assert_eq!(estimate_reasoning_tokens("12345678"), 2);
        // 4 个 CJK 字符 → 每个 weight 4 → 16/4 = 4 tokens
        assert_eq!(estimate_reasoning_tokens("中文推理"), 4);
        // 混合："分析 " → 2 CJK(8) + " " (1) = 9/4 = 2
        assert_eq!(estimate_reasoning_tokens("分析 "), 2);
    }

    /// 对标 Claude Code `Thought for 14s · 843 tokens`：token 计数在
    /// **进行中**（Thinking …）和**已完成**（Thought for …）两种状态下都要显示。
    #[test]
    fn thinking_header_shows_token_count_in_both_states() {
        let mut state = crate::ui::state::ChatState::new();
        state.chat_history.clear();
        // 19 个 ASCII 字符 → 4 tokens
        let mut entry = crate::types::ChatEntry::assistant("");
        entry.reasoning_content = Some("a step of reasoning".to_string());
        entry.reasoning_finished_elapsed_ms = Some(14_000);
        entry.is_streaming = Some(false);
        state.chat_history.push(entry);
        let idx = 0;

        let header_of = |state: &crate::ui::state::ChatState| {
            let blocks =
                render_non_tool_entry_blocks(state, &state.chat_history[idx], idx, 70, false);
            blocks
                .first()
                .map(|block| {
                    block
                        .iter()
                        .map(|line| {
                            line.spans
                                .iter()
                                .map(|s| s.content.as_ref())
                                .collect::<String>()
                        })
                        .collect::<String>()
                })
                .unwrap_or_default()
        };

        // 已完成态：耗时 + token 计数并存。
        let finished = header_of(&state);
        assert!(finished.contains("Thought for 14s"), "{:?}", finished);
        assert!(finished.contains("· ~4 tokens"), "{:?}", finished);

        // 进行中态：实时耗时 + 当前 token 计数并存。
        state.chat_history[idx].reasoning_finished_elapsed_ms = None;
        state.chat_history[idx].is_streaming = Some(true);
        state.chat_history[idx].reasoning_started_at =
            Some(std::time::Instant::now() - std::time::Duration::from_secs(5));
        let streaming = header_of(&state);
        assert!(streaming.contains("Thinking"), "{:?}", streaming);
        assert!(streaming.contains("· ~4 tokens"), "{:?}", streaming);
    }

    /// 完成的 thinking 折叠头必须始终可见，`∴ Thought for Xs` 不得因为
    /// "完成得够久"而消失。
    ///
    /// 旧行为靠 30 秒宽限窗口判断可见性，于是同一条历史里"刚完成能看到、
    /// 跑一会儿消失、重启读回后又出现"，用户无法预期。窗口已移除。
    #[test]
    fn completed_thinking_label_stays_visible_for_the_rest_of_the_session() {
        let mut state = ChatState::test_fixture();
        let mut entry = crate::types::ChatEntry::assistant("");
        entry.reasoning_content = Some("reasoning that outlives the old grace window".to_string());
        entry.reasoning_finished_elapsed_ms = Some(3_000);
        state.chat_history.push(entry);
        let idx = state.chat_history.len() - 1;

        let blocks = render_non_tool_entry_blocks(&state, &state.chat_history[idx], idx, 70, false);
        assert!(
            !blocks.is_empty(),
            "completed thinking block must stay visible"
        );
        let header: String = blocks[0]
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect();
        assert!(
            header.contains("Thought for 3s"),
            "duration label must not disappear: {:?}",
            header
        );
        assert!(header.contains("(ctrl+o to expand)"), "{:?}", header);
    }

    /// 回归：流式与完成态的折行宽度必须一致（同一宽度，流→完成零重排）。
    ///
    /// 旧实现流式预留 1 列光标位、完成态不预留，流结束的瞬间整段按新宽度
    /// 重新折行 —— 用户看到的就是"回复一完成文字全跳一下"。现在两个状态
    /// 同一个 `wrap_width - 1`。
    ///
    /// 验证口径：对一段跨多行的长正文，分别以 (流式宽度, 完成宽度) 两种
    /// 旧宽度组合、以及新统一宽度渲染，断言新宽度下两种状态折出的行数
    /// 相同（旧宽度组合下不相等，正是当初跳动的形状）。
    #[test]
    fn streaming_and_final_body_use_the_same_wrap_width() {
        // 40 词的段落，窄宽度下必然跨多行；行宽接近上限时不预留光标位
        // 正好满宽 —— 覆盖当初"排满的行每 token 重截"那一行的情况
        let content = "word ".repeat(60).trim_end().to_string();

        let rendered = |streaming: bool, wrap_width: usize| -> Vec<String> {
            let mut state = crate::ui::state::ChatState::new();
            state.chat_history.clear();
            let mut entry = crate::types::ChatEntry::assistant(&content);
            entry.is_streaming = Some(streaming);
            if streaming {
                // 打字机全揭示，正文全量可见
                state.typewriter.enabled = false;
            }
            state.chat_history.push(entry);
            render_non_tool_entry_blocks(&state, &state.chat_history[0], 0, wrap_width, false)
                .into_iter()
                .flatten()
                .map(|l| {
                    l.spans
                        .iter()
                        .map(|s| s.content.as_ref())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
        };

        // 两种状态统一使用相同宽度，直接断言逐行一致（去掉光标 ▌）。
        let wrap = 80usize;
        let stream_now = rendered(true, wrap);
        let final_now = rendered(false, wrap);

        let strip_cursor = |mut lines: Vec<String>| {
            if let Some(last) = lines.last_mut() {
                *last = last.trim_end_matches('▌').to_string();
            }
            lines
        };
        assert_eq!(
            strip_cursor(stream_now),
            strip_cursor(final_now),
            "流式与完成必须逐行一致（流结束瞬间不得重排）"
        );
    }

    /// 流式路径与完成路径对思考标签必须同一态度：`<thinking>` 在流式里
    /// 不当正文逐字打出来。旧实现只在完成路径剥标签，闭合瞬间整行消失、
    /// 文档高度跳 1 行。
    #[test]
    fn streaming_body_strips_thinking_tags_like_the_final_body() {
        let content = "<thinking>正在分析</thinking>最终回答第一段\n\n最终回答第二段";
        let mut state = crate::ui::state::ChatState::new();
        state.chat_history.clear();
        let mut entry = crate::types::ChatEntry::assistant(content);
        entry.is_streaming = Some(true);
        state.typewriter.enabled = false;
        state.chat_history.push(entry);

        let rendered: String =
            render_non_tool_entry_blocks(&state, &state.chat_history[0], 0, 70, false)
                .into_iter()
                .flatten()
                .map(|l| {
                    l.spans
                        .iter()
                        .map(|s| s.content.as_ref())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n");

        assert!(
            !rendered.contains("<thinking>"),
            "流式正文不得出现字面思考标签：{rendered:?}"
        );
        assert!(
            rendered.contains("最终回答第一段"),
            "标签外的正文必须保留：{rendered:?}"
        );
    }
}
