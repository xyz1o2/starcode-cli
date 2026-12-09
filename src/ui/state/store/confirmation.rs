//! 待确认队列（工具审批排队）。
//!
use super::*;

impl ChatState {
    /// 把排队中的下一张确认卡设为当前等待回答的卡。
    ///
    /// 返回 `false` 表示队列已空。调用方通常是 [`Self::clear_pending_confirmation`]：
    /// 一张卡刚被回答/拒绝/取消，下一条并发请求要接上，否则它的门禁会一直等。
    pub fn activate_next_queued_confirmation(&mut self) -> bool {
        let Some(queued) = self.pending_confirmation_queue.pop_front() else {
            return false;
        };
        let valid = self
            .chat_history
            .get(queued.entry_idx)
            .is_some_and(|entry| {
                entry.confirmation_correlation_id.as_deref() == Some(queued.tool_call_id.as_str())
                    && entry.confirmation.as_ref().is_some_and(|confirmation| {
                        confirmation.outcome_state == crate::types::ConfirmationOutcomeState::Queued
                    })
            })
            && !self
                .cancelled_confirmation_ids
                .contains(&queued.tool_call_id);
        if !valid {
            // 历史被清掉或请求已作废，不能把旧索引指向的卡重新激活。
            return self.activate_next_queued_confirmation();
        }

        // 排队时把 outcome 写成占位文案，现在要恢复成可回答的选项列表。
        if let Some(confirmation) = self.chat_history[queued.entry_idx].confirmation.as_mut() {
            confirmation.outcome = None;
            confirmation.outcome_state = crate::types::ConfirmationOutcomeState::Pending;
        }
        self.chat_history[queued.entry_idx].is_streaming = Some(false);
        self.rendered_cache.remove(&queued.entry_idx);
        self.virtual_list.mark_dirty(queued.entry_idx);

        self.pending_confirmation_entry_idx = Some(queued.entry_idx);
        self.pending_message_id = Some(queued.message_id);
        self.pending_tool_call_id = Some(queued.tool_call_id);
        self.pending_confirmation_originating_id = queued.originating_tool_call_id;
        self.is_awaiting_confirmation = true;
        self.confirmation_feedback_mode = false;
        self.pending_confirmation_feedback.clear();
        self.pending_confirmation_choice = if queued.is_ask { 0 } else { 1 };
        self.pending_question_selections.clear();
        self.pending_other_input.clear();
        self.pending_question_other_focused = false;
        self.pending_question_index = 0;
        self.pending_question_answers.clear();
        self.pending_question_drafts.clear();
        self.pending_question_scroll = 0;
        self.chat_list_state.select(Some(queued.entry_idx));
        self.auto_follow = true;
        self.ensure_permission_modal();
        true
    }

    /// 整个回合结束/中断：队列里的请求不再有意义，把卡片标成已取消。
    ///
    /// 注意顺序：先清队列再 [`Self::clear_pending_confirmation`]，否则清当前卡时
    /// 会把一张已经失效的请求重新变成等待态。
    pub fn discard_pending_confirmation_queue(&mut self, reason: &str) {
        let queued: Vec<QueuedConfirmation> = self.pending_confirmation_queue.drain(..).collect();
        for item in queued {
            if let Some(entry) = self.chat_history.get_mut(item.entry_idx) {
                if let Some(confirmation) = entry.confirmation.as_mut() {
                    confirmation.outcome = Some(reason.to_string());
                    confirmation.outcome_state = crate::types::ConfirmationOutcomeState::Cancelled;
                }
            }
            self.rendered_cache.remove(&item.entry_idx);
            self.virtual_list.mark_dirty(item.entry_idx);
        }
    }

    /// 按总线 correlation 精确作废；不改写用户已经做出的裁决。
    pub fn cancel_confirmation_by_correlation_id(&mut self, correlation_id: &str, reason: &str) {
        self.cancelled_confirmation_ids
            .insert(correlation_id.to_string());
        self.pending_confirmation_queue
            .retain(|item| item.tool_call_id != correlation_id);
        for (idx, entry) in self.chat_history.iter_mut().enumerate() {
            if entry.confirmation_correlation_id.as_deref() != Some(correlation_id) {
                continue;
            }
            if let Some(confirmation) = entry.confirmation.as_mut() {
                if matches!(
                    confirmation.outcome_state,
                    crate::types::ConfirmationOutcomeState::Pending
                        | crate::types::ConfirmationOutcomeState::Queued
                ) {
                    confirmation.outcome = Some(reason.to_string());
                    confirmation.outcome_state = crate::types::ConfirmationOutcomeState::Cancelled;
                    entry.is_streaming = Some(false);
                    self.rendered_cache.remove(&idx);
                    self.virtual_list.mark_dirty(idx);
                }
            }
        }
        if self.pending_tool_call_id.as_deref() == Some(correlation_id) {
            self.clear_pending_confirmation();
        }
    }

    /// 工具已有结果，活动卡与排队卡都必须作废，而非仅清等待标志。
    pub fn cancel_confirmations_for_originating_id(&mut self, originating_id: &str) {
        let ids = self.pending_confirmation_ids(|origin| origin == Some(originating_id));
        let reason = crate::core::i18n::t1("ui.confirm.cancelled_tool_done");
        for id in ids {
            self.cancel_confirmation_by_correlation_id(&id, &reason);
        }
    }

    /// 保持工具结果处理器的既有入口；当前卡和排队卡均按真实来源收尾。
    pub fn remove_queued_confirmation_by_originating_id(&mut self, originating_id: &str) {
        self.cancel_confirmations_for_originating_id(originating_id);
    }

    /// 主流终态只收尾由真实工具事件证明属于该回合的请求。
    /// 无来源和后台子代理审批不能因共享总线附带同一个 message_id 被误杀。
    pub fn cancel_confirmations_for_message(
        &mut self,
        message_id: u64,
        reason: &str,
    ) -> Vec<String> {
        let ids = self.pending_confirmation_ids(|origin| {
            origin
                .and_then(|id| self.tool_call_message_ids.get(id))
                .copied()
                == Some(message_id)
        });
        for id in &ids {
            self.cancel_confirmation_by_correlation_id(id, reason);
        }
        ids
    }

    fn pending_confirmation_ids(&self, matches: impl Fn(Option<&str>) -> bool) -> Vec<String> {
        let mut ids: Vec<String> = self
            .pending_confirmation_queue
            .iter()
            .filter(|item| matches(item.originating_tool_call_id.as_deref()))
            .map(|item| item.tool_call_id.clone())
            .collect();
        if self.is_awaiting_confirmation
            && matches(self.pending_confirmation_originating_id.as_deref())
        {
            if let Some(id) = &self.pending_tool_call_id {
                ids.push(id.clone());
            }
        }
        ids
    }

    /// 当前这张卡处理完了，接上下一张排队的卡。
    pub fn clear_pending_confirmation(&mut self) {
        // 回答路径会先写裁决；其他清理路径不能留下历史中的假可操作选项。
        if let Some(idx) = self.pending_confirmation_entry_idx {
            if let Some(confirmation) = self
                .chat_history
                .get_mut(idx)
                .and_then(|entry| entry.confirmation.as_mut())
            {
                if confirmation.outcome_state == crate::types::ConfirmationOutcomeState::Pending {
                    confirmation.outcome =
                        Some(crate::core::i18n::t1("ui.confirm.cancelled_tool_done"));
                    confirmation.outcome_state = crate::types::ConfirmationOutcomeState::Cancelled;
                    if let Some(id) = &self.pending_tool_call_id {
                        self.cancelled_confirmation_ids.insert(id.clone());
                    }
                    self.rendered_cache.remove(&idx);
                    self.virtual_list.mark_dirty(idx);
                }
            }
        }
        self.close_permission_modal();
        self.is_awaiting_confirmation = false;
        self.pending_message_id = None;
        self.pending_tool_call_id = None;
        self.pending_confirmation_originating_id = None;
        self.pending_confirmation_entry_idx = None;
        self.pending_confirmation_feedback.clear();
        self.confirmation_feedback_mode = false;
        self.pending_question_other_focused = false;
        self.pending_other_input.clear();
        self.pending_question_selections.clear();
        self.pending_question_index = 0;
        self.pending_question_answers.clear();
        self.pending_question_drafts.clear();
        self.pending_question_scroll = 0;
        if !self.activate_next_queued_confirmation() {
            self.auto_follow = true;
        }
    }
}
