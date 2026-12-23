use crate::agent::agent_core::Agent;
use crate::types::StarMessage;

impl Agent {
    pub fn replace_session_messages(&mut self, mut messages: Vec<StarMessage>) {
        crate::agent::message_processing::restore_summary_markers(&mut messages);
        self.session_messages = messages;
        self.pending_local_context.clear();
    }

    pub fn push_message(&mut self, message: StarMessage) {
        self.session_messages.push(message);
    }

    pub fn clear_session_messages(&mut self) {
        self.session_messages.clear();
        self.pending_local_context.clear();
    }

    pub async fn force_compress_session_messages(
        &mut self,
        instructions: Option<&str>,
    ) -> Result<
        crate::agent::workflows::context_compression::CompressionResult,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        if self.session_messages.is_empty() {
            return Ok(
                crate::agent::workflows::context_compression::CompressionResult {
                    messages: Vec::new(),
                    was_compacted: false,
                    original_token_count: 0,
                    new_token_count: 0,
                    threshold_tokens: 0,
                    decision: "empty_session",
                },
            );
        }

        let root = self.config.session_hook_root().ok();
        let ledger = &self.config.hook_once_ledger;
        if crate::agent::workflows::context_compression::can_force_compress(&self.session_messages)
        {
            let pre = crate::runtime::hooks::run_manual_compact_hooks(
                root.as_deref(),
                ledger,
                instructions,
                None,
            )
            .await;
            for note in pre.assistant_notes {
                ledger.defer_note(note);
            }
            if !pre.blocking_failures.is_empty() {
                return Err(crate::core::i18n::t1("hook.compact_blocked")
                    .replace("{failures}", &pre.blocking_failures.join("\n- "))
                    .into());
            }
        }

        let result = self
            .context_compressor
            .force_compress(
                self.session_messages.clone(),
                Some(&self.client),
                instructions,
            )
            .await?;
        if result.was_compacted {
            self.session_messages = result.messages.clone();
            let post = crate::runtime::hooks::run_manual_compact_hooks(
                root.as_deref(),
                ledger,
                None,
                Some((result.original_token_count, result.new_token_count)),
            )
            .await;
            for note in post.assistant_notes {
                ledger.defer_note(note);
            }
        }
        Ok(result)
    }

    pub fn append_external_tool_result(
        &mut self,
        tool_call: &crate::types::StarToolCall,
        tool_result: &crate::types::ToolResult,
    ) {
        if self.session_messages.is_empty() {
            self.session_messages.push(StarMessage::system(
                "Session context initialized.".to_string(),
            ));
        }

        self.session_messages
            .push(StarMessage::assistant_with_tool_calls(vec![
                tool_call.clone()
            ]));
        self.session_messages.push(StarMessage::tool(
            tool_call.id.clone(),
            // `llm_content` 优先：那是工具写给模型的那份正文（`output` 只是
            // 给 UI 看的摘要）。两者不同时只发 `output` 等于把结果丢掉。
            crate::agent::tool_helpers::llm_facing_content(tool_result),
        ));
    }
}
