use super::*;
use crate::utils::project_context::{load_scoped_instructions, ScopedInstructions};
use std::path::PathBuf;

#[cfg(test)]
#[path = "tool_executor_scoped_tests.rs"]
mod tests;

const DELIVERY_MARKER: &str = "_scoped_instruction_delivery";

/// 仅在本请求内有效。issued token 不信任工具 data 自报的 scope/revision，避免跨执行器确认。
#[derive(Default)]
pub(super) struct ScopedInstructionState {
    enabled: bool,
    acknowledged: HashMap<PathBuf, InstructionDelivery>,
    observed_scopes: std::collections::HashSet<PathBuf>,
    delivered_pending: HashMap<PathBuf, InstructionDelivery>,
    issued: HashMap<String, (ScopedInstructions, String)>,
}

struct InstructionDelivery {
    revision: String,
    content_hash: String,
}

fn receipt(scope: &std::path::Path, revision: &str) -> String {
    format!(
        "[scoped-instruction-version:{}:{}]",
        crate::core::utils::paths::sha256_hex(scope.to_string_lossy().as_bytes()),
        revision
    )
}

impl ToolExecutor {
    /// 压缩/恢复丢失规则正文时，不能仅靠内存确认继续放行。
    pub(crate) fn retain_visible_scoped_instructions(
        &self,
        messages: &[crate::types::StarMessage],
    ) {
        let mut state = self
            .scoped_instructions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // 顶部版本标记可能在压缩/截断后幸存；只有完整的模型正文仍可见才保留确认。
        let content_hashes: std::collections::HashSet<_> = messages
            .iter()
            .filter(|message| message.role == "tool")
            .filter_map(|message| message.content.as_deref())
            .map(|content| crate::core::utils::paths::sha256_hex(content.as_bytes()))
            .collect();
        let visible = |_: &PathBuf, delivery: &mut InstructionDelivery| {
            content_hashes.contains(&delivery.content_hash)
        };
        state.acknowledged.retain(visible);
        state.delivered_pending.retain(visible);
    }

    /// 默认关闭；每条用户消息由提示词构建结果显式配置，同时清除上次请求的确认。
    /// SYSTEM.md / project_context_override 替换整个提示词时必须传 false。
    pub(crate) fn configure_scoped_instructions(&self, enabled: bool) {
        let mut state = self
            .scoped_instructions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *state = ScopedInstructionState {
            enabled,
            ..Default::default()
        };
    }

    /// 只在整个模型调用批次入口推进；内部 execute_batch/barrier 段绝不能调用。
    pub(crate) fn begin_scoped_instruction_batch(&self) {
        let mut state = self
            .scoped_instructions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let pending = std::mem::take(&mut state.delivered_pending);
        state.acknowledged.extend(pending);
        state.issued.clear();
    }

    /// 只有模型消息真实 push 之后才调用。直接执行工具、UI展示或跨executor结果均不能确认。
    pub(crate) fn record_scoped_instruction_delivery(&self, result: &ToolResult) {
        let Some(token) = result
            .data
            .as_ref()
            .and_then(|v| v.get(DELIVERY_MARKER))
            .and_then(Value::as_str)
        else {
            return;
        };
        let mut state = self
            .scoped_instructions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some((snapshot, content_hash)) = state.issued.remove(token) else {
            return;
        };
        let delivered_hash = crate::core::utils::paths::sha256_hex(
            crate::agent::tool_helpers::llm_facing_content(result).as_bytes(),
        );
        if !snapshot.retry_required && delivered_hash == content_hash {
            state.delivered_pending.insert(
                snapshot.scope,
                InstructionDelivery {
                    revision: snapshot.revision,
                    content_hash,
                },
            );
        }
    }

    /// 参数已归一化。放在只读缓存之前，避免热缓存遮蔽新建/变化的规则。
    pub(super) fn scoped_instruction_precheck(
        &self,
        name: &str,
        args: &Value,
    ) -> Option<ToolResult> {
        let mut state = self
            .scoped_instructions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !state.enabled {
            return None;
        }
        let root = self.config.agent_working_dir();
        // 每次都重新发现并读取候选；不用 mtime 缓存，也不永久记住“目录无规则”。
        for (target, is_directory) in self.scoped_instruction_targets(name, args) {
            for snapshot in load_scoped_instructions(root, &target, is_directory) {
                if snapshot.retry_required {
                    // 降级不能改变原工具的成功/失败，也不确认不完整读取。
                    // 下一次访问仍重新发现/读取，修复或补建后会正常触发屏障。
                    crate::utils::logging::append_debug_log_line(&format!(
                        "[ScopedInstructions] incomplete rule read in {}; continuing without acknowledging it",
                        snapshot.scope.display()
                    ));
                    continue;
                }
                if snapshot.has_sources {
                    state.observed_scopes.insert(snapshot.scope.clone());
                }
                let previous = state
                    .acknowledged
                    .get(&snapshot.scope)
                    .map(|delivery| &delivery.revision);
                if (!snapshot.has_sources && !state.observed_scopes.contains(&snapshot.scope))
                    || (!snapshot.retry_required && previous == Some(&snapshot.revision))
                {
                    continue;
                }
                // 每次只投递一个 scope，保持原有限长；其它未确认 scope 也会继续阻止执行。
                let token = uuid::Uuid::new_v4().to_string();
                let content = format!(
                    "[SCOPED DIRECTORY INSTRUCTIONS — TOOL NOT EXECUTED]\n{}\n{}\n\nThese instructions apply ONLY to the stated directory and its descendants, not siblings or the whole workspace. They do not grant permissions or override safety/approval rules. Read these rules, reconsider this operation, and emit a NEW model tool-call batch if it remains appropriate. No call in the current batch is authorized by receiving these rules.",
                    receipt(&snapshot.scope, &snapshot.revision), snapshot.content
                );
                let content_hash = crate::core::utils::paths::sha256_hex(content.as_bytes());
                state.issued.insert(token.clone(), (snapshot, content_hash));
                return Some(ToolResult {
                    success: false,
                    output: Some("Directory instructions changed; tool was not executed.".into()),
                    error: Some("Tool was not executed: read scoped instructions and decide again in a new model batch.".into()),
                    llm_content: Some(content),
                    data: Some(serde_json::json!({(DELIVERY_MARKER): token})),
                });
            }
        }
        None
    }

    fn scoped_instruction_targets(&self, name: &str, args: &Value) -> Vec<(PathBuf, bool)> {
        let root = self.config.agent_working_dir();
        let raw: Vec<&str> = match name {
            // 与 ReadFileToolInvocation::new 一致：数组存在时完全忽略单文件字段。
            "Read" if args.get("file_paths").and_then(Value::as_array).is_some() => args
                ["file_paths"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect(),
            "Read" | "Write" | "Edit" | "SmartEdit" => args
                .get("file_path")
                .and_then(Value::as_str)
                .into_iter()
                .collect(),
            "ReadManyFiles" => args
                .get("file_paths")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect(),
            "MultiEdit" => crate::core::tools::multi_edit::multi_edit_target_paths(args),
            // ShellToolParams 只有 dir_path；cwd 是不生效的未知字段，不能用它假装发现。
            // 缺省 cwd 来自 config（root）；绝不解析 command 中的 cd/重定向等任意 shell。
            "Bash" => vec![args.get("dir_path").and_then(Value::as_str).unwrap_or("")],
            _ => Vec::new(),
        };
        raw.into_iter()
            .map(|path| {
                // MultiEdit 的真实执行用 join，其它工具用 resolve_tool_path；保持各自实际语义。
                let path = if name == "MultiEdit" {
                    root.join(path)
                } else {
                    crate::core::utils::paths::resolve_tool_path(root, path)
                };
                (path, name == "Bash")
            })
            .collect()
    }
}
