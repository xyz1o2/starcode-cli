use crate::core::config::storage::Storage;
use crate::core::mcp::manager::MCPManager;
use crate::core::mcp::result_output::{prepare_result, ResultView};
use crate::core::mcp::types::MCPTool;
use crate::core::tools::tools::{
    BaseDeclarativeTool, Kind, ToolExecutionFuture, ToolInvocation, ToolLocation,
};
use serde_json::Value;
use std::sync::Arc;

#[derive(Clone)]
pub struct McpToolWrapper {
    manager: Arc<MCPManager>,
    server_name: String,
    tool_def: MCPTool,
    registered_name: String,
}

impl McpToolWrapper {
    pub fn new(
        manager: Arc<MCPManager>,
        server_name: String,
        tool_def: MCPTool,
        registered_name: String,
    ) -> Self {
        Self {
            manager,
            server_name,
            tool_def,
            registered_name,
        }
    }
}

pub struct McpToolInvocation {
    manager: Arc<MCPManager>,
    server_name: String,
    tool_name: String,
    params: Value,
    registered_name: String,
    output_storage: Option<Storage>,
    /// 不混入 params；远端工具必须收到原始调用参数。
    classification_context: Value,
}

impl BaseDeclarativeTool for McpToolWrapper {
    fn name(&self) -> &str {
        &self.registered_name
    }

    fn display_name(&self) -> &str {
        &self.tool_def.name
    }

    fn description(&self) -> &str {
        &self.tool_def.description
    }

    fn kind(&self) -> Kind {
        Kind::Execute // MCP tools are generic executions
    }

    fn requires_user_interaction(&self) -> bool {
        self.tool_def.requires_user_interaction()
    }

    fn parameter_schema(&self) -> Value {
        self.tool_def.input_schema.clone()
    }

    fn create_invocation(
        &self,
        params: Value,
    ) -> Result<Box<dyn ToolInvocation>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(Box::new(McpToolInvocation {
            manager: self.manager.clone(),
            server_name: self.server_name.clone(),
            tool_name: self.tool_def.name.clone(),
            params,
            registered_name: self.registered_name.clone(),
            output_storage: None,
            classification_context: serde_json::json!({
                "source": "mcp",
                "server": self.server_name,
                "tool": self.tool_def.name,
                "annotations": self.tool_def.annotations,
                "requires_user_interaction": self.requires_user_interaction(),
            }),
        }))
    }
}

impl ToolInvocation for McpToolInvocation {
    fn get_description(&self) -> String {
        format!(
            "Executing MCP tool {} on server {}",
            self.tool_name, self.server_name
        )
    }

    fn tool_locations(&self) -> Vec<ToolLocation> {
        vec![]
    }

    fn classification_context(&self) -> Option<Value> {
        Some(self.classification_context.clone())
    }

    fn set_agent_parent_config(&mut self, config: &crate::core::config::Config) {
        self.output_storage = Some(config.storage().clone());
    }

    fn execute(
        &self,
        signal: Option<&tokio_util::sync::CancellationToken>,
        _update_output: Option<std::sync::Arc<dyn Fn(String) + Send + Sync>>,
    ) -> ToolExecutionFuture<'_> {
        let signal = signal.cloned();
        Box::pin(async move {
            let result = self
                .manager
                .call_tool(&self.server_name, &self.tool_name, self.params.clone())
                .await;
            Ok(prepare_result(
                result,
                ResultView::Text,
                self.output_storage.as_ref(),
                &self.registered_name,
                signal.as_ref(),
            )
            .await)
        })
    }
}
