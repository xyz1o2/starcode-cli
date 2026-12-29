//! `TodoWrite` 工具。
//!
//!
//! - 输入是**强类型的 todos 数组** `{content, status, activeForm}`，`deny_unknown_fields`
//!   严格校验。形状不对就报错回给模型让它自己重试 —— 不做任何"字符串里解 JSON"
//! 的兜底（strictObject 哲学：宁可报错也不猜）。
//! - 每次调用**整表替换**当前清单；全部 completed 时清单清空（
//!   `newTodos = allDone ? [] : todos`）。
//! - 持久化仍复用 `TaskManager`/`TaskGraph`（`.star/tasks*.json`），task panel 的
//!   `reload()` 路径因此保持不变；`activeForm` 存进 [`TaskNode::active_form`]。

use crate::core::config::Config;
use crate::core::tasks::manager::TaskManager;
use crate::core::tasks::models::{TaskGraph, TaskNode, TaskStatus};
use crate::core::tools::tools::{BaseDeclarativeTool, ToolInvocation, ToolLocation, ToolResult};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

/// 只允许三种状态；Blocked/Skipped 属于共享任务清单（task_* 工具族），不进 checklist。
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "snake_case")]
pub struct TodoItemInput {
    /// 祈使句："Run tests"
    pub content: String,
    pub status: TodoStatus,
    /// 进行时："Running tests"（面板/转圈在 in_progress 时显示）。
    /// schema 按外部工具声明 camelCase `activeForm`，这里两种拼法都收。
    #[serde(alias = "activeForm")]
    pub active_form: String,
}

#[derive(Deserialize, Debug, Default)]
pub struct TodoWriteParams {
    pub todos: Vec<TodoItemInput>,
}

/// 顶层可接受的数组键。`todos` 是规范名；其余是模型常见的别名 ——
/// 同一个工具换个模型/换个轮次叫法不一致，是常事。
const TODO_LIST_KEYS: &[&str] = &["todos", "items", "tasks", "task_list", "todo_list"];

/// 解析并校验入参。
///
/// # 为什么要"宽容"
///
/// 以前这里是**全或无**的严格反序列化（`deny_unknown_fields`）：模型只要形状
/// 差一点点（整个 `todos` 键没带、把单条待办当成整个对象、顺手带个 `id`），
/// 整次调用直接失败；而失败信息是 serde 的原文（"missing field `todos`"），
/// 模型往往照着同一个形状重试 —— 白烧一个回合，现场就是这么来的。
///
/// 现在的边界：
/// - **顶层仍然严格**：出现 `todos` 之外的键（旧的 `operation` envelope 之类）
///   一律报错 —— 宽容吞掉它会让模型以为更新成功，实际把清单清空了；
/// - **条目宽容**：多余字段忽略（`id` 之类）、`status` 缺省 `pending`、
///   `activeForm` 缺省用 `content`；
/// - **形状别名**：数组键认 `todos`/`items`/`tasks`/…；把**单条**待办当成整个
///   对象也认（模型理解为"更新一条"）。
pub(crate) fn parse_todo_write_params(params: &Value) -> Result<TodoWriteParams, String> {
    let object = params.as_object().ok_or_else(|| {
        format!(
            "invalid TodoWrite parameters: expected an object, got {}",
            json_type_name(params)
        )
    })?;

    let list_key = TODO_LIST_KEYS
        .iter()
        .copied()
        .find(|key| object.contains_key(*key));

    let items: Vec<Value> = match list_key {
        Some(key) => {
            // 顶层夹带别的键 → 旧式 envelope，必须拒（见函数注释）。
            let unknown: Vec<&str> = object
                .keys()
                .map(|name| name.as_str())
                .filter(|name| *name != key)
                .collect();
            if !unknown.is_empty() {
                return Err(format!(
                    "invalid TodoWrite parameters: unexpected key(s) {unknown:?} next to `{key}`; \
                     expected {{\"todos\":[{{\"content\":\"...\",\"status\":\"pending|in_progress|completed\",\"activeForm\":\"...\"}}]}}"
                ));
            }
            let value = object.get(key).unwrap_or(&Value::Null);
            value.as_array().cloned().ok_or_else(|| {
                format!("invalid TodoWrite parameters: `{key}` must be an array of todo items")
            })?
        }
        None => {
            // 没有数组键：可能是"单条待办当成整个对象"。
            if object.contains_key("content") {
                vec![params.clone()]
            } else {
                return Err("invalid TodoWrite parameters: missing field `todos` \
                     (expected {\"todos\":[{\"content\":\"...\",\"status\":\"pending|in_progress|completed\",\"activeForm\":\"...\"}]})".to_string());
            }
        }
    };

    let mut todos = Vec::with_capacity(items.len());
    for raw in &items {
        todos.push(parse_todo_item(raw)?);
    }
    Ok(TodoWriteParams { todos })
}

fn parse_todo_item(raw: &Value) -> Result<TodoItemInput, String> {
    let object = raw.as_object().ok_or_else(|| {
        "invalid TodoWrite parameters: each todo item must be an object".to_string()
    })?;

    let content = object
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if content.trim().is_empty() {
        return Err("invalid TodoWrite parameters: todo content cannot be empty".to_string());
    }

    let status = match object.get("status") {
        None | Some(Value::Null) => TodoStatus::Pending,
        Some(value) => serde_json::from_value::<TodoStatus>(value.clone()).map_err(|err| {
            format!(
                "invalid TodoWrite parameters: todo status is invalid ({err}); \
                 use pending | in_progress | completed"
            )
        })?,
    };

    // `activeForm` 缺省就用 content —— 面板只在 in_progress 时显示它，
    // 拿 content 顶上不丢信息（严格模式下这里会直接失败）。
    let active_form = object
        .get("activeForm")
        .or_else(|| object.get("active_form"))
        .and_then(Value::as_str)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .unwrap_or(content)
        .to_string();

    Ok(TodoItemInput {
        content: content.to_string(),
        status,
        active_form,
    })
}

fn json_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// 生成替换后的任务图。全部 completed → 空图（清单完成即清空）。
///
/// `prev` 是落盘文件里的旧图。TodoWrite 每次整表替换，节点 id 全换新的，
/// 但完成时间戳要尽量延续：面板的 30s TTL（`is_completed_expired`）和
/// "最近完成排最前"的排序都读 `completed_at`，如果每次重写都盖成 now，
/// 模型只要不停地把已完成项原样发回来，它们就永远不过期，清单被 顶满
/// 下不去。按 content（= 落库后的 title）匹配旧节点，命中就沿用旧时间戳。
fn next_todo_graph(items: &[TodoItemInput], prev: &TaskGraph) -> TaskGraph {
    let mut graph = TaskGraph::new();
    if items
        .iter()
        .all(|item| item.status == TodoStatus::Completed)
    {
        return graph;
    }
    // content → 最近一次完成时间。重名条目取最旧的，保持"更早完成"的语义。
    let mut prev_completed_at: HashMap<&str, DateTime<Utc>> = HashMap::new();
    for n in prev.nodes.values() {
        if n.status != TaskStatus::Completed {
            continue;
        }
        let Some(t) = n.completed_at else {
            continue;
        };
        prev_completed_at
            .entry(n.title.as_str())
            .and_modify(|old| {
                if t < *old {
                    *old = t;
                }
            })
            .or_insert(t);
    }

    for item in items {
        let mut node = TaskNode::new(item.content.clone());
        node.status = match item.status {
            TodoStatus::Pending => TaskStatus::Pending,
            TodoStatus::InProgress => TaskStatus::InProgress,
            TodoStatus::Completed => TaskStatus::Completed,
        };
        // 只有 completed 盖时间戳；回到 pending/in_progress 要清掉，否则
        // 旧的 completed_at 会让它被 TTL 误删（toggle_status 同理）。
        node.completed_at = if node.status == TaskStatus::Completed {
            Some(
                prev_completed_at
                    .get(item.content.as_str())
                    .copied()
                    .unwrap_or_else(Utc::now),
            )
        } else {
            None
        };
        node.active_form = Some(item.active_form.clone());
        graph.root_ids.push(node.id.clone());
        graph.nodes.insert(node.id.clone(), node);
    }
    graph
}

pub struct TodoWriteTool {
    name: String,
    config: Arc<Config>,
    session_id: Option<String>,
    team_name: Option<String>,
}

impl TodoWriteTool {
    pub fn new(config: Arc<Config>) -> Self {
        Self {
            name: "TodoWrite".to_string(),
            config,
            session_id: None,
            team_name: None,
        }
    }

    /// 设置会话ID以启用会话隔离
    pub fn with_session_id(mut self, session_id: String) -> Self {
        self.session_id = Some(session_id);
        self
    }

    /// 设置团队名称以启用团队隔离
    pub fn with_team_name(mut self, team_name: String) -> Self {
        self.team_name = Some(team_name);
        self
    }

    /// 显式 team/session 保持优先，否则调用时解析当前运行身份。
    fn task_file(&self) -> PathBuf {
        if self.session_id.is_some() || self.team_name.is_some() {
            return TaskManager::resolve_task_file(
                self.config.working_dir(),
                self.session_id.as_deref(),
                self.team_name.as_deref(),
            );
        }
        TaskManager::task_file_for_config(&self.config)
    }
}

impl BaseDeclarativeTool for TodoWriteTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn display_name(&self) -> &str {
        "Todo Write"
    }

    fn description(&self) -> &str {
        "Update the todo list for the current session. To be used proactively and often to track progress and pending tasks. Keep exactly one task in_progress while work remains, and set every task to completed once the work is done — a fully completed list is cleared. Always provide both content (imperative) and activeForm (present continuous) for each task."
    }

    fn kind(&self) -> crate::core::tools::tools::Kind {
        crate::core::tools::tools::Kind::Edit
    }

    fn parameter_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["todos"],
            "properties": {
                "todos": {
                    "type": "array",
                    "description": "The updated todo list",
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["content", "status", "activeForm"],
                        "properties": {
                            "content": {
                                "type": "string",
                                "minLength": 1,
                                "description": "The imperative form describing what needs to be done (e.g., \"Run tests\")"
                            },
                            "status": {
                                "type": "string",
                                "enum": ["pending", "in_progress", "completed"],
                                "description": "Task state; only ONE task may be in_progress at a time"
                            },
                            "activeForm": {
                                "type": "string",
                                "minLength": 1,
                                "description": "Present continuous form shown during execution (e.g., \"Running tests\")"
                            }
                        }
                    }
                }
            }
        })
    }

    fn create_invocation(
        &self,
        params: serde_json::Value,
    ) -> Result<Box<dyn ToolInvocation>, Box<dyn std::error::Error + Send + Sync>> {
        let params = parse_todo_write_params(&params)
            .map_err(Box::<dyn std::error::Error + Send + Sync>::from)?;
        Ok(Box::new(TodoWriteInvocation {
            params,
            path: self.task_file(),
            workspace: self.config.working_dir().clone(),
        }))
    }
}

pub struct TodoWriteInvocation {
    params: TodoWriteParams,
    path: PathBuf,
    workspace: PathBuf,
}

impl ToolInvocation for TodoWriteInvocation {
    fn get_description(&self) -> String {
        format!("Update todo list ({} items)", self.params.todos.len())
    }

    fn tool_locations(&self) -> Vec<ToolLocation> {
        Vec::new()
    }

    fn execute(
        &self,
        _signal: Option<&tokio_util::sync::CancellationToken>,
        _update_output: Option<Arc<dyn Fn(String) + Send + Sync>>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<ToolResult, Box<dyn std::error::Error>>>
                + Send
                + '_,
        >,
    > {
        let items = self.params.todos.clone();
        let count = items.len();
        let path = self.path.clone();
        let workspace = self.workspace.clone();

        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let mut manager =
                    TaskManager::load_from_file(&path).unwrap_or_else(|_| TaskManager::new());
                // 整表替换前把旧图交给 next_todo_graph：旧节点的 completed_at 按
                // content 沿用，面板的 30s TTL 不会每次重写都被重置。
                manager.graph = next_todo_graph(&items, &manager.graph);
                manager
                    .save_to_file(&path)
                    .map_err(|e| format!("Failed to save todo list: {}", e))?;
                Ok::<(), String>(())
            })
            .await
            .map_err(|e| {
                Box::new(std::io::Error::other(e.to_string())) as Box<dyn std::error::Error>
            })?
            .map_err(|e| Box::new(std::io::Error::other(e)) as Box<dyn std::error::Error>)?;

            // tool_result 文案：确认写入 + 敦促继续用清单跟踪进度
            Ok(ToolResult {
                llm_content: None,
                return_display: None,
                output: "Todos have been modified successfully. Ensure that you continue to use the todo list to track your progress. Please proceed with the current tasks if applicable. If every task is now completed the list has been cleared; do not leave finished work as in_progress or pending.".to_string(),
                error: None,
                data: Some(json!({
                    "workspace": workspace.display().to_string(),
                    "count": count,
                })),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::tasks::models::{TaskGraph, TaskStatus as GraphTaskStatus};
    use chrono::Utc;

    /// 子进程执行完整工具链，保证未绑定 UI 的 headless、新进程及共享模式都被覆盖。
    #[test]
    fn task_scope_isolation_across_processes() {
        let directory = tempfile::tempdir().unwrap();
        let run = |mode: &str, shared: bool| {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "core::tools::tasks::tests::task_scope_child",
                    "--ignored",
                    "--test-threads=1",
                ])
                .env("STAR_TEST_TODO_ROOT", directory.path())
                .env("STAR_TEST_TODO_MODE", mode)
                .env_remove("STARCODE_TASKS_SHARED");
            if shared {
                command.env("STARCODE_TASKS_SHARED", "1");
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "{mode}: {} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        };
        run("writer", false);
        run("reader", false);
        run("shared-writer", true);
        run("shared-reader", true);
        run("switch", false);
        run("subagents", false);
        run("shared-subagents", true);
    }

    #[tokio::test]
    #[ignore = "invoked in a temporary project by task_scope_isolation_across_processes"]
    async fn task_scope_child() {
        use crate::core::tools::task_management::{TaskGetTool, TaskListTool, TaskUpdateTool};
        let directory = PathBuf::from(std::env::var_os("STAR_TEST_TODO_ROOT").unwrap());
        let mode = std::env::var("STAR_TEST_TODO_MODE").unwrap();
        let config_for = |session: &str, headless: bool| {
            Arc::new(Config::new(crate::core::config::ConfigParameters {
                session_id: session.to_string(),
                cwd: directory.clone(),
                target_dir: directory.clone(),
                headless: Some(headless),
                ..Default::default()
            }))
        };
        let config = config_for(&uuid::Uuid::new_v4().to_string(), true);
        let tool = TodoWriteTool::new(config.clone());
        let payload = json!({"todos": [{"content": "private todo", "status": "in_progress", "activeForm": "working"}]});
        let path = tool.task_file();
        let shared = mode.starts_with("shared-");
        assert_eq!(
            path == TaskManager::task_file_for_workspace(&directory),
            shared
        );
        let fallback = TaskManager::current_task_file(&directory);
        if !shared {
            assert_ne!(fallback, TaskManager::task_file_for_workspace(&directory));
            assert_eq!(fallback, TaskManager::current_task_file(&directory));
        }
        if mode.ends_with("subagents") {
            // 复用父会话的原始配置，只变换真实派生时会改变的深度与执行身份。
            let child_config = |identity: &str| {
                let mut child = (*config).clone();
                child.recursion_depth = 1;
                child.agent_identity = Some(identity.to_owned());
                Arc::new(child)
            };
            let child_a = child_config("child-a");
            let child_b = child_config("child-b");
            let todo_a = TodoWriteTool::new(child_a.clone());
            let todo_b = TodoWriteTool::new(child_b.clone());
            assert_eq!(todo_a.task_file() == todo_b.task_file(), shared);
            if !shared {
                assert_ne!(todo_a.task_file(), path);
                assert_ne!(todo_b.task_file(), path);
            }
            for (tool, content) in [
                (&todo_a, "child-a first"),
                (&todo_b, "child-b only"),
                (&todo_a, "child-a updated"),
            ] {
                tool.create_invocation(json!({"todos":[{"content":content,"status":"in_progress","activeForm":"working"}]}))
                    .unwrap().execute(None, None).await.unwrap();
            }
            let output = TaskListTool::new(child_b.clone())
                .create_invocation(json!({}))
                .unwrap()
                .execute(None, None)
                .await
                .unwrap();
            assert_eq!(output.output.contains("child-a updated"), shared);
            assert_eq!(output.output.contains("child-b only"), !shared);
            // 主会话切换和同一子代理的新回合都不能改变其既有存储归属。
            let original_path = todo_a.task_file();
            TaskManager::set_current_session_id(Some("another-parent-session"));
            assert_eq!(
                TodoWriteTool::new(child_config("child-a")).task_file(),
                original_path
            );
            let mut other_session = (*child_b).clone();
            other_session.session_id = "other-owner".to_owned();
            assert_eq!(
                TaskManager::task_file_for_config(&other_session) == todo_b.task_file(),
                shared
            );
        } else if mode.ends_with("writer") {
            tool.create_invocation(payload)
                .unwrap()
                .execute(None, None)
                .await
                .unwrap();
            let graph = TaskManager::load_from_file(&path).unwrap().graph;
            let id = graph.root_ids[0].clone();
            let get = TaskGetTool::new(config.clone())
                .create_invocation(json!({"task_id": id}))
                .unwrap();
            assert_eq!(
                get.execute(None, None).await.unwrap().data.unwrap()["title"],
                "private todo"
            );
            let update = TaskUpdateTool::new(config.clone())
                .create_invocation(json!({"task_id": id, "subject": "updated private todo"}))
                .unwrap();
            assert!(update.execute(None, None).await.unwrap().error.is_none());
            assert_eq!(
                TaskManager::load_from_file(&path)
                    .unwrap()
                    .get_task(&id)
                    .unwrap()
                    .title,
                "updated private todo"
            );
            // 另一个未绑定会话的进程不能读到这个 fallback 文件。
            if !shared {
                TaskManager::new().save_to_file(&fallback).unwrap();
                std::fs::write(
                    directory.join("writer-fallback-path"),
                    fallback.to_string_lossy().as_bytes(),
                )
                .unwrap();
            }
        } else if mode.ends_with("reader") {
            let result = TaskListTool::new(config.clone())
                .create_invocation(json!({}))
                .unwrap()
                .execute(None, None)
                .await
                .unwrap();
            if shared {
                assert!(result.output.contains("updated private todo"));
            } else {
                assert!(!path.exists());
                assert!(result.output.contains("No tasks found"));
                let previous =
                    std::fs::read_to_string(directory.join("writer-fallback-path")).unwrap();
                assert_ne!(fallback, PathBuf::from(previous));
                assert!(!fallback.exists());
            }
        } else {
            // UI 启动的绑定先于首次 tick；长生命周期工具随恢复和 clear 立即切换。
            TaskManager::set_current_session_id(Some("auto-startup"));
            let interactive = config_for("startup", false);
            let long_lived = TodoWriteTool::new(interactive.clone());
            assert_eq!(
                long_lived.task_file(),
                TaskManager::current_task_file(&directory)
            );
            long_lived
                .create_invocation(payload.clone())
                .unwrap()
                .execute(None, None)
                .await
                .unwrap();
            TaskManager::set_current_session_id(Some("restored"));
            let restored = long_lived.task_file();
            assert_eq!(
                restored,
                TaskManager::task_file_for_session(&directory, "restored")
            );
            assert!(!restored.exists());
            long_lived
                .create_invocation(payload)
                .unwrap()
                .execute(None, None)
                .await
                .unwrap();
            TaskManager::set_current_session_id(None);
            let cleared = long_lived.task_file();
            assert_ne!(cleared, restored);
            assert_eq!(cleared, TaskManager::current_task_file(&directory));
            assert!(!cleared.exists());
            TaskManager::set_current_session_id(None);
            assert_ne!(long_lived.task_file(), cleared);
            TaskManager::set_current_session_id(Some("restored"));
            assert_eq!(long_lived.task_file(), restored);
            let mut child = (*interactive).clone();
            child.recursion_depth = 1;
            child.session_id = "child-owner".to_string();
            assert_eq!(
                TaskManager::task_file_for_config(&child),
                TaskManager::task_file_for_session(&directory, "child-owner")
            );
            assert_eq!(
                long_lived.task_file(),
                restored,
                "child config must not take over lead identity"
            );
            let mut moved = (*interactive).clone();
            moved.cwd = directory.join("moved");
            assert_eq!(
                TaskManager::task_file_for_config(&moved),
                TaskManager::current_task_file(moved.working_dir())
            );
        }
    }

    /// 形态（camelCase activeForm）原样通过
    #[test]
    fn parses_cc_shaped_payload() {
        let params = json!({
            "todos": [
                { "content": "Run tests", "status": "in_progress", "activeForm": "Running tests" },
                { "content": "Build the project", "status": "pending", "activeForm": "Building the project" },
            ]
        });
        let parsed = parse_todo_write_params(&params).unwrap();
        assert_eq!(parsed.todos.len(), 2);
        assert_eq!(parsed.todos[0].status, TodoStatus::InProgress);
        assert_eq!(parsed.todos[0].active_form, "Running tests");
        assert_eq!(parsed.todos[1].status, TodoStatus::Pending);
    }

    /// snake_case `active_form` 同样接受
    #[test]
    fn accepts_snake_case_active_form() {
        let params = json!({
            "todos": [
                { "content": "安装 recharts 图表库", "status": "pending", "active_form": "安装 recharts 图表库中" },
            ]
        });
        let parsed = parse_todo_write_params(&params).unwrap();
        assert_eq!(parsed.todos[0].active_form, "安装 recharts 图表库中");
    }

    /// 空 content 必须报错；空 `activeForm` 则**回落到 content**（面板只在
    /// in_progress 时显示它，严格模式下这里会直接失败 —— 白烧一个回合）。
    #[test]
    fn rejects_empty_content_but_falls_back_for_active_form() {
        let empty_content =
            json!({ "todos": [{ "content": "  ", "status": "pending", "activeForm": "x" }] });
        assert!(parse_todo_write_params(&empty_content).is_err());

        let empty_active_form =
            json!({ "todos": [{ "content": "x", "status": "pending", "activeForm": "" }] });
        let parsed = parse_todo_write_params(&empty_active_form).unwrap();
        assert_eq!(
            parsed.todos[0].active_form, "x",
            "activeForm 缺省用 content"
        );
    }

    /// 顶层仍然严格：旧式 `operation` envelope 必须报错（宽容吞掉它会让模型
    /// 以为更新成功，实际把清单清空了）。
    #[test]
    fn rejects_the_legacy_envelope() {
        let legacy = json!({ "operation": { "action": "add", "title": "t" }, "todos": [] });
        let err = parse_todo_write_params(&legacy).expect_err("旧 envelope 必须被拒");
        assert!(err.contains("operation"), "{err}");
    }

    /// 现场事故：模型把**单条**待办当成了整个对象（没有 `todos` 键）。
    /// 这种形状偏差不该让整次调用失败。
    #[test]
    fn accepts_a_single_todo_object() {
        let params = json!({ "content": "Run tests", "status": "in_progress", "activeForm": "Running tests" });
        let parsed = parse_todo_write_params(&params).unwrap();
        assert_eq!(parsed.todos.len(), 1);
        assert_eq!(parsed.todos[0].content, "Run tests");
        assert_eq!(parsed.todos[0].status, TodoStatus::InProgress);
    }

    /// 数组键的常见别名（同一个工具，不同模型叫法不一致）。
    #[test]
    fn accepts_common_list_aliases() {
        for key in ["items", "tasks", "task_list", "todo_list"] {
            let mut map = serde_json::Map::new();
            map.insert(
                key.to_string(),
                json!([{ "content": "Do it", "status": "pending", "activeForm": "Doing it" }]),
            );
            let parsed = parse_todo_write_params(&Value::Object(map)).unwrap();
            assert_eq!(parsed.todos.len(), 1, "别名 `{key}` 应被接受");
        }
    }

    /// 条目里的多余字段（`id` 之类）忽略，不让整次调用失败。
    #[test]
    fn ignores_extra_item_fields() {
        let params = json!({
            "todos": [{ "content": "t", "status": "pending", "activeForm": "t", "id": "1" }]
        });
        let parsed = parse_todo_write_params(&params).unwrap();
        assert_eq!(parsed.todos.len(), 1);
    }

    /// 缺省的 `status` / `activeForm` 用默认值，别把模型打回重试。
    #[test]
    fn defaults_missing_status_and_active_form() {
        let params = json!({ "todos": [{ "content": "Do it" }] });
        let parsed = parse_todo_write_params(&params).unwrap();
        assert_eq!(parsed.todos[0].status, TodoStatus::Pending);
        assert_eq!(parsed.todos[0].active_form, "Do it");
    }

    /// 报错必须**可执行**：模型看到形状就能一次改对，而不是照着
    /// serde 原文再错一遍。
    #[test]
    fn the_error_message_shows_the_expected_shape() {
        let err = parse_todo_write_params(&json!({})).expect_err("空对象必须报错");
        assert!(err.contains("missing field `todos`"), "{err}");
        assert!(err.contains("\"todos\""), "{err}");
        assert!(err.contains("activeForm"), "{err}");
    }

    /// 状态枚举外的值（旧版的 Blocked 等）报错回给模型
    #[test]
    fn rejects_unknown_status() {
        let bad = json!({ "todos": [{ "content": "t", "status": "blocked", "activeForm": "t" }] });
        assert!(parse_todo_write_params(&bad).is_err());
    }

    /// 图构建：顺序保持、状态映射、active_form 落位
    #[test]
    fn next_todo_graph_maps_fields_and_order() {
        let params = parse_todo_write_params(&json!({
            "todos": [
                { "content": "a", "status": "completed", "activeForm": "doing a" },
                { "content": "b", "status": "in_progress", "activeForm": "doing b" },
            ]
        }))
        .unwrap();
        let graph = next_todo_graph(&params.todos, &TaskGraph::new());
        assert_eq!(graph.nodes.len(), 2);
        assert_eq!(graph.root_ids.len(), 2);
        let first = graph
            .nodes
            .get(&graph.root_ids[0])
            .expect("first node exists");
        assert_eq!(first.title, "a");
        assert_eq!(first.status, GraphTaskStatus::Completed);
        let second = graph
            .nodes
            .get(&graph.root_ids[1])
            .expect("second node exists");
        assert_eq!(second.status, GraphTaskStatus::InProgress);
        assert_eq!(second.active_form.as_deref(), Some("doing b"));
    }

    /// 全部 completed → 清单清空（newTodos = allDone ? [] : todos）
    #[test]
    fn all_completed_clears_graph() {
        let params = parse_todo_write_params(&json!({
            "todos": [
                { "content": "a", "status": "completed", "activeForm": "doing a" },
                { "content": "b", "status": "completed", "activeForm": "doing b" },
            ]
        }))
        .unwrap();
        let graph = next_todo_graph(&params.todos, &TaskGraph::new());
        assert!(graph.nodes.is_empty());
        assert!(graph.root_ids.is_empty());
    }

    /// 双重序列化的 content 不做任何解包 —— 就是普通字符串，原样展示。
    /// （纠偏：宽容兜底已在 86c5b85 引入、在本轮对标重构中移除。）
    #[test]
    fn double_encoded_content_stays_literal() {
        let raw = r#"{"title": "安装 recharts", "status": "in_progress"}"#;
        let params = parse_todo_write_params(&json!({
            "todos": [{ "content": raw, "status": "pending", "activeForm": "安装中" }]
        }))
        .unwrap();
        assert_eq!(params.todos[0].content, raw);
        let graph = next_todo_graph(&params.todos, &TaskGraph::new());
        let node = graph.nodes.get(&graph.root_ids[0]).expect("node exists");
        assert_eq!(node.title, raw);
    }

    /// 回归：completed 项必须带 `completed_at`，否则面板的 30s TTL
    /// （`TaskPanel::is_completed_expired`）永远判 false，项既不淡出也不
    /// 排到末尾，清单被已完成项顶满——用户看到的就是"Todo 有残留"。
    /// pending / in_progress 项则必须留 None，否则会被 TTL 误删。
    #[test]
    fn completed_items_get_timestamp_others_get_none() {
        let params = parse_todo_write_params(&json!({
            "todos": [
                { "content": "done", "status": "completed", "activeForm": "doing done" },
                { "content": "running", "status": "in_progress", "activeForm": "doing running" },
                { "content": "later", "status": "pending", "activeForm": "doing later" },
            ]
        }))
        .unwrap();
        let graph = next_todo_graph(&params.todos, &TaskGraph::new());
        let by_title = |t: &str| {
            graph
                .nodes
                .values()
                .find(|n| n.title == t)
                .unwrap_or_else(|| panic!("node {t} exists"))
        };
        assert!(
            by_title("done").completed_at.is_some(),
            "completed 必须有时间戳"
        );
        assert!(
            by_title("running").completed_at.is_none(),
            "in_progress 不能带旧时间戳"
        );
        assert!(
            by_title("later").completed_at.is_none(),
            "pending 不能带旧时间戳"
        );
    }

    /// 回归：TodoWrite 整表替换时节点 id 全换，`completed_at` 若一并盖成 now，
    /// 只要模型反复把已完成项原样发回来，它们就永不过期。命中同 content 的
    /// 旧节点必须沿用旧时间戳；新完成的才盖 now。
    #[test]
    fn completed_at_is_inherited_from_matching_previous_node() {
        let params = parse_todo_write_params(&json!({
            "todos": [
                { "content": "a", "status": "pending", "activeForm": "doing a" },
                { "content": "b", "status": "pending", "activeForm": "doing b" },
            ]
        }))
        .unwrap();
        let mut prev = next_todo_graph(&params.todos, &TaskGraph::new());
        let old_stamp = Utc::now() - chrono::Duration::seconds(120);
        let node_a = prev
            .nodes
            .values_mut()
            .find(|n| n.title == "a")
            .expect("node a exists");
        node_a.status = GraphTaskStatus::Completed;
        node_a.completed_at = Some(old_stamp);

        // 模型把 a 原样标 completed 发回来，b 还没做
        let params2 = parse_todo_write_params(&json!({
            "todos": [
                { "content": "a", "status": "completed", "activeForm": "doing a" },
                { "content": "b", "status": "pending", "activeForm": "doing b" },
            ]
        }))
        .unwrap();
        let graph = next_todo_graph(&params2.todos, &prev);
        let a = graph
            .nodes
            .values()
            .find(|n| n.title == "a")
            .expect("node a exists");
        assert_eq!(
            a.completed_at,
            Some(old_stamp),
            "同 content 的已完成项要沿用旧时间戳，否则 TTL 每次重写都重置"
        );
    }

    /// 第一次完成的项没有旧时间戳可沿用，盖当前时间。
    #[test]
    fn newly_completed_gets_fresh_timestamp() {
        let params = parse_todo_write_params(&json!({
            "todos": [{ "content": "a", "status": "pending", "activeForm": "doing a" }]
        }))
        .unwrap();
        let prev = next_todo_graph(&params.todos, &TaskGraph::new());
        let before = Utc::now();

        // b 保留 pending，否则全完成会触发"清单清空"，a 根本不进图
        let params2 = parse_todo_write_params(&json!({
            "todos": [
                { "content": "a", "status": "completed", "activeForm": "doing a" },
                { "content": "b", "status": "pending", "activeForm": "doing b" },
            ]
        }))
        .unwrap();
        let graph = next_todo_graph(&params2.todos, &prev);
        let a = graph
            .nodes
            .values()
            .find(|n| n.title == "a")
            .expect("node a exists");
        let stamp = a.completed_at.expect("completed 项有时间戳");
        assert!(stamp >= before, "新完成项的时间戳不该早于写入时刻");
    }

    /// 从 completed 回到 pending/in_progress 要清掉 `completed_at`，
    /// 否则它仍会被 30s TTL 当成已完成项删掉。
    #[test]
    fn reopening_clears_completed_at() {
        let params = parse_todo_write_params(&json!({
            "todos": [
                { "content": "a", "status": "completed", "activeForm": "doing a" },
                { "content": "b", "status": "pending", "activeForm": "doing b" },
            ]
        }))
        .unwrap();
        let prev = next_todo_graph(&params.todos, &TaskGraph::new());

        let params2 = parse_todo_write_params(&json!({
            "todos": [
                { "content": "a", "status": "in_progress", "activeForm": "doing a" },
                { "content": "b", "status": "pending", "activeForm": "doing b" },
            ]
        }))
        .unwrap();
        let graph = next_todo_graph(&params2.todos, &prev);
        let a = graph
            .nodes
            .values()
            .find(|n| n.title == "a")
            .expect("node a exists");
        assert_eq!(a.status, GraphTaskStatus::InProgress);
        assert!(a.completed_at.is_none(), "重开的项目必须清掉完成时间戳");
    }

    /// 真实落盘回环：参数 → 图 → save_to_file → load_from_file → 面板可见状态。
    ///
    /// 此前的测试全部在内存里进行，save/load 之间隔着 `repair_task_graph` 与
    /// JSON 序列化 —— 磁盘格式一旦和内存形状漂移（字段改名、枚举序列化方式
    /// 变化），只有真实用户重新打开会话时才会撞上。这条测试把全流程走一遍：
    /// 三种状态、顺序、active_form 都必须毫发无损地过一遍磁盘。
    #[test]
    fn todo_write_survives_a_real_disk_round_trip() {
        let params = parse_todo_write_params(&json!({
            "todos": [
                { "content": "写入", "status": "completed", "activeForm": "写入中" },
                { "content": "校验", "status": "in_progress", "activeForm": "校验中" },
                { "content": "收尾", "status": "pending", "activeForm": "收尾中" },
            ]
        }))
        .unwrap();
        let mut manager = TaskManager::new();
        manager.graph = next_todo_graph(&params.todos, &TaskGraph::new());

        let path = std::env::temp_dir().join(format!(
            "star_todo_roundtrip_{}_{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("时钟正常")
                .as_nanos()
        ));
        manager.save_to_file(&path).expect("落盘成功");
        let reloaded = TaskManager::load_from_file(&path).expect("重载成功");
        let _ = std::fs::remove_file(&path);

        assert_eq!(reloaded.graph.root_ids.len(), 3, "三条都应保留");
        assert_eq!(reloaded.graph.root_ids.len(), reloaded.graph.nodes.len());
        let by_title = |t: &str| {
            reloaded
                .graph
                .nodes
                .values()
                .find(|n| n.title == t)
                .unwrap_or_else(|| panic!("重载后应存在节点 {t}"))
        };
        let done = by_title("写入");
        assert_eq!(done.status, GraphTaskStatus::Completed);
        assert!(done.completed_at.is_some(), "完成时间戳应随磁盘保留");
        assert_eq!(done.active_form.as_deref(), Some("写入中"));
        assert_eq!(by_title("校验").status, GraphTaskStatus::InProgress);
        assert_eq!(by_title("校验").active_form.as_deref(), Some("校验中"));
        assert_eq!(by_title("收尾").status, GraphTaskStatus::Pending);
    }
}
