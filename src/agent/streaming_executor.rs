//! 分区工具执行器
//!
//! 只读工具并发执行，写入工具串行执行。此前文件里还带着一套未被调用的
//! 流式状态机（progress 通道、span 存储、pending/in-progress 队列），
//! agent 循环实际只使用 [`StreamingToolExecutor::execute_partitioned`]，
//! 其余状态已移除。

use crate::agent::tool_executor::ToolExecutor;
use crate::types::{StarToolCall, ToolResult};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

pub struct StreamingToolExecutor {
    tool_executor: Arc<ToolExecutor>,
}

impl StreamingToolExecutor {
    pub fn new(tool_executor: Arc<ToolExecutor>, _max_concurrent: usize) -> Self {
        Self { tool_executor }
    }

    /// 分区执行工具调用：只读工具并发，写入工具串行。
    pub async fn execute_partitioned(
        &mut self,
        tool_calls: Vec<StarToolCall>,
        abort_signal: Option<CancellationToken>,
    ) -> Vec<ToolResult> {
        use futures::future::join_all;

        let mut results = Vec::with_capacity(tool_calls.len());
        let mut readonly_calls = Vec::new();
        let mut write_calls = Vec::new();
        let mut readonly_indices = Vec::new();
        let mut write_indices = Vec::new();

        for (i, call) in tool_calls.into_iter().enumerate() {
            if self.tool_executor.is_tool_read_only(&call.function.name) {
                readonly_calls.push(call);
                readonly_indices.push(i);
            } else {
                write_calls.push(call);
                write_indices.push(i);
            }
        }

        results.resize_with(readonly_calls.len() + write_calls.len(), || ToolResult {
            success: false,
            output: None,
            error: Some("Not executed".to_string()),
            data: None,
            llm_content: None,
        });

        if !readonly_calls.is_empty() {
            let futures: Vec<_> = readonly_calls
                .iter()
                .map(|call| {
                    let executor = self.tool_executor.clone();
                    let call_clone = call.clone();
                    let abort = abort_signal.clone();
                    async move { executor.execute(&call_clone, None, abort).await }
                })
                .collect();

            let readonly_results = join_all(futures).await;
            for (i, result) in readonly_results.into_iter().enumerate() {
                results[readonly_indices[i]] = result;
            }
        }

        for (i, call) in write_calls.iter().enumerate() {
            let result = self
                .tool_executor
                .execute(call, None, abort_signal.clone())
                .await;
            results[write_indices[i]] = result;
        }

        results
    }
}
