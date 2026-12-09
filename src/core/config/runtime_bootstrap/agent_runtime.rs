use crate::core::config::Config;
use crate::core::confirmation_bus::MessageBus;
use crate::core::state::GlobalState;
use crate::core::tools::ToolRegistry;
use crate::llm::client::StarClient;
use std::sync::Arc;

pub(super) fn register_agent_runtime_tools(
    tool_registry: &Arc<ToolRegistry>,
    config: &Arc<Config>,
    message_bus: &Arc<MessageBus>,
    global_state: &Arc<GlobalState>,
    client: &StarClient,
) {
    register_skill_tool(client, config, tool_registry, message_bus);
    register_agent_editing_tools(tool_registry, config, message_bus, global_state, client);
    register_agent_observability_tools(tool_registry, config, client);
    register_agent_execution_tools(tool_registry, config, message_bus, client);
    register_tool_search(tool_registry, config);
}

fn register_agent_editing_tools(
    tool_registry: &Arc<ToolRegistry>,
    config: &Arc<Config>,
    message_bus: &Arc<MessageBus>,
    global_state: &Arc<GlobalState>,
    client: &StarClient,
) {
    use crate::tools::editor::smart_edit::SmartEditTool;
    tool_registry.register_tool(Arc::new(SmartEditTool::new_with_working_dir(
        client.clone(),
        config.agent_working_dir().to_path_buf(),
    )));

    use crate::core::tools::multi_edit::MultiEditTool;
    tool_registry.register_tool(Arc::new(MultiEditTool::new(
        config.clone(),
        global_state.clone(),
    )));

    use crate::core::tools::notebook_edit::NotebookEditTool;
    tool_registry.register_tool(Arc::new(NotebookEditTool::new(
        config.clone(),
        global_state.clone(),
    )));

    use crate::core::tools::notebook_read::NotebookReadTool;
    // 必须传 global_state：没有它 notebook_read 无从登记 read state，而
    // notebook_edit 的前置检查会因此永远为真，`NotebookRead` → `NotebookEdit`
    // 这条被工具说明写死的路径 100% 被 [edit_file_not_read] 拦下。
    tool_registry.register_tool(Arc::new(NotebookReadTool::new(
        config.clone(),
        global_state.clone(),
    )));

    crate::utils::logging::append_debug_log_line(
        "SmartEditTool registered (LLM fix strategy enabled).",
    );

    ensure_fallback_core_tools(config, tool_registry, message_bus, global_state);
}

fn register_agent_observability_tools(
    tool_registry: &Arc<ToolRegistry>,
    config: &Arc<Config>,
    client: &StarClient,
) {
    use crate::core::tools::web_fetch::WebFetchTool;
    // 带客户端注册：WebFetch 的 `prompt` 参数靠它把整页压成一个答案，主上下文里就不用
    // 塞几万字符的网页了（对标 Claude Code 的 WebFetch）
    tool_registry.register_tool(Arc::new(WebFetchTool::with_client(client.clone())));

    // WebSearch 由 CoreRuntime 层按 is_core_tool_enabled("WebSearch") 注册；
    // 此处不得再无条件注册，否则 core_tools 白名单形同虚设。

    use crate::tools::git_insight::GitInsightTool;
    tool_registry.register_tool(Arc::new(GitInsightTool::with_working_dir(
        config.agent_working_dir().to_path_buf(),
    )));

    use crate::tools::github_pr_comments::GhPrCommentsTool;
    tool_registry.register_tool(Arc::new(GhPrCommentsTool::with_base_dir(
        config.agent_working_dir().to_path_buf(),
    )));

    use crate::tools::memory::MemoryTool;
    tool_registry.register_tool(Arc::new(MemoryTool::with_base_dir(
        config.agent_working_dir().to_path_buf(),
    )));
}

fn register_agent_execution_tools(
    tool_registry: &Arc<ToolRegistry>,
    config: &Arc<Config>,
    message_bus: &Arc<MessageBus>,
    client: &StarClient,
) {
    // 后台 SubAgent 异步执行器 + 全局通知队列 + Agent 间消息 hub。
    //
    // hub 从 RuntimeServices 取（bootstrap 里创建的进程级单例）：装配时挂上，
    // `Agent::new` 与 skill fork 出的子 agent 构造时也从 config 读到同一个
    // hub，lead / worker / fork 的注册表与邮箱就永远是一份。
    let subagent_runner = crate::agent::StarAgentRunner::shared(client.clone(), config.clone());
    let async_runner = config.runtime_notification_queue().map(|queue| {
        let mut runner = crate::agent::subagent::runner::AsyncSubagentRunner::new(
            subagent_runner.clone(),
            queue,
        );
        if let Some(hub) = config.runtime_agent_hub() {
            runner = runner.with_agent_hub(hub);
        }
        Arc::new(runner)
    });

    use crate::core::tools::agent_tool::AgentTool;
    let mut agent_tool = AgentTool::new(subagent_runner.clone());
    if let Some(ref runner) = async_runner {
        crate::utils::logging::append_debug_log_line(
            "[AgentTool] AsyncSubagentRunner installed (background subagents enabled).",
        );
        agent_tool = agent_tool.with_async_runner(runner.clone());
    }
    tool_registry.register_tool(Arc::new(agent_tool));

    use crate::core::tools::tasks::TodoWriteTool;
    tool_registry.register_tool(Arc::new(TodoWriteTool::new(config.clone())));

    use crate::core::tools::diagnostics::GetDiagnosticsTool;
    tool_registry.register_tool(Arc::new(GetDiagnosticsTool::new(config.clone())));

    use crate::core::tools::enter_plan_mode::EnterPlanModeTool;
    tool_registry.register_tool(Arc::new(EnterPlanModeTool::new(
        config.clone(),
        message_bus.clone(),
    )));

    use crate::core::tools::exit_plan_mode::ExitPlanModeTool;
    // exit_plan_mode 同样由 CoreRuntime 层按门控注册；仅在缺失时兜底补齐，
    // 保证 headless / 精简装配路径下仍能退出 Plan 模式。
    if tool_registry.get_tool("ExitPlanMode").is_none() {
        tool_registry.register_tool(Arc::new(ExitPlanModeTool::new(
            config.clone(),
            message_bus.clone(),
        )));
    }

    use crate::core::tools::enter_worktree::EnterWorktreeTool;
    tool_registry.register_tool(Arc::new(EnterWorktreeTool::new(
        config.clone(),
        message_bus.clone(),
    )));

    use crate::core::tools::exit_worktree::ExitWorktreeTool;
    tool_registry.register_tool(Arc::new(ExitWorktreeTool::new(
        config.clone(),
        message_bus.clone(),
    )));

    use crate::core::tools::project_map::ProjectMapTool;
    tool_registry.register_tool(Arc::new(ProjectMapTool::new(config.clone())));

    use crate::core::tools::run_tests::RunTestsTool;
    tool_registry.register_tool(Arc::new(RunTestsTool::new(config.clone())));

    use crate::core::tools::codebase_search::CodebaseSearchTool;
    tool_registry.register_tool(Arc::new(CodebaseSearchTool::new(config.clone())));
    tool_registry.register_tool(Arc::new(
        crate::core::tools::repo_map_tool::RepoMapTool::with_base_dir(
            config.agent_working_dir().to_path_buf(),
        ),
    ));

    use crate::core::tools::shell::ShellTool;
    tool_registry.register_tool(Arc::new(ShellTool::new(
        config.clone(),
        Some(client.clone()),
    )));

    // ── Scheduling & Background ──────────────────────────────
    use crate::core::tools::background_task::BackgroundTaskTool;
    tool_registry.register_tool(Arc::new(BackgroundTaskTool::new(config.clone())));

    // ── Bash background-task governance（对标 CC 的 TaskOutput / KillShell）──
    use crate::core::tools::bash_tasks::{BashTaskOutputTool, KillShellTool};
    tool_registry.register_tool(Arc::new(BashTaskOutputTool::new()));
    tool_registry.register_tool(Arc::new(KillShellTool::new()));

    use crate::core::tools::cron::{CronCreateTool, CronDeleteTool, CronListTool};
    tool_registry.register_tool(Arc::new(CronCreateTool::new(config.clone())));
    tool_registry.register_tool(Arc::new(CronListTool::new(config.clone())));
    tool_registry.register_tool(Arc::new(CronDeleteTool::new(config.clone())));

    // ── Remote Trigger ───────────────────────────────────────
    use crate::core::tools::remote_trigger::RemoteTriggerTool;
    tool_registry.register_tool(Arc::new(RemoteTriggerTool::new()));

    // ── Snippets ─────────────────────────────────────────────
    use crate::core::tools::snip::SnipTool;
    tool_registry.register_tool(Arc::new(SnipTool::new(config.clone())));

    // ── Self-tuning ──────────────────────────────────────────
    // 让模型在运行中调自己的运行期设置，见 `core::self_tuning`。
    // 刻意**不进** CORE_TOOL_NAMES：常驻工具列表会持续诱导模型去调参数，而它
    // 只该在确实观察到问题（上下文吃紧、输出被截断）时通过 tool_search 找到它。
    use crate::core::tools::self_config::SelfConfigTool;
    tool_registry.register_tool(Arc::new(SelfConfigTool::new(config.clone())));

    // ── PR Suggestions ───────────────────────────────────────
    use crate::core::tools::suggest_pr::SuggestBackgroundPRTool;
    tool_registry.register_tool(Arc::new(SuggestBackgroundPRTool::new(config.clone())));

    // ── Schedule Wakeup ──────────────────────────────────────
    use crate::core::tools::schedule_wakeup::ScheduleWakeupTool;
    tool_registry.register_tool(Arc::new(ScheduleWakeupTool::new()));

    // ── MCP Auth ─────────────────────────────────────────────
    use crate::core::tools::mcp_auth::McpAuthTool;
    tool_registry.register_tool(Arc::new(McpAuthTool::new()));

    // ── Cross-Agent Messaging ───────────────────────────────
    use crate::core::tools::cross_agent::SendMessageTool;
    let mut send_msg_tool = SendMessageTool::new(config.clone());
    if let Some(ref runner) = async_runner {
        send_msg_tool = send_msg_tool.with_agent_registry(runner.clone());
    }
    tool_registry.register_tool(Arc::new(send_msg_tool));

    // ── Task Management Extensions ──────────────────────────
    use crate::core::tools::task_management::{
        TaskGetTool, TaskListTool, TaskOutputTool, TaskStopTool, TaskUpdateTool,
    };
    tool_registry.register_tool(Arc::new(TaskGetTool::new(config.clone())));
    tool_registry.register_tool(Arc::new(TaskListTool::new(config.clone())));
    tool_registry.register_tool(Arc::new(TaskUpdateTool::new(config.clone())));
    tool_registry.register_tool(Arc::new(TaskOutputTool::new(config.clone())));
    tool_registry.register_tool(Arc::new(TaskStopTool::new(config.clone())));

    // ── Process Monitor ─────────────────────────────────────
    use crate::core::tools::monitor::MonitorTool;
    tool_registry.register_tool(Arc::new(MonitorTool::new()));

    // ── Brief/Summary ───────────────────────────────────────
    use crate::core::tools::brief::BriefTool;
    tool_registry.register_tool(Arc::new(BriefTool::new()));

    // ── Workflow Execution ──────────────────────────────────
    use crate::core::tools::workflow::WorkflowTool;
    tool_registry.register_tool(Arc::new(WorkflowTool::new(config.clone())));

    // ── Git Advanced Features ───────────────────────────────
    use crate::core::tools::git_pr_subscribe::GitPrSubscribeTool;
    tool_registry.register_tool(Arc::new(GitPrSubscribeTool::new(config.clone())));

    use crate::core::tools::git_rewind::GitRewindTool;
    tool_registry.register_tool(Arc::new(GitRewindTool::new(config.clone())));

    use crate::core::tools::git_commit_attribution::GitCommitAttributionTool;
    tool_registry.register_tool(Arc::new(GitCommitAttributionTool::new(config.clone())));

    use crate::core::tools::git_autofix_pr::GitAutofixPrTool;
    tool_registry.register_tool(Arc::new(GitAutofixPrTool::new(config.clone())));

    // ── MCP Resource Tools ──────────────────────────────────
    use crate::core::tools::mcp_resources::McpListResourcesTool;
    tool_registry.register_tool(Arc::new(McpListResourcesTool::new()));

    use crate::core::tools::mcp_resources::McpReadResourceTool;
    tool_registry.register_tool(Arc::new(McpReadResourceTool::new()));
}

fn register_tool_search(tool_registry: &Arc<ToolRegistry>, config: &Arc<Config>) {
    use crate::core::tools::tool_search::ToolSearchTool;
    tool_registry.register_tool(Arc::new(ToolSearchTool::with_config(
        tool_registry.clone(),
        config.clone(),
    )));
}

fn register_skill_tool(
    client: &StarClient,
    config: &Arc<Config>,
    tool_registry: &Arc<ToolRegistry>,
    message_bus: &Arc<MessageBus>,
) {
    use crate::agent::tools::SkillTool;

    let env_enable_skill = std::env::var("STAR_ENABLE_SKILL_TOOL")
        .ok()
        .map(|v| {
            let v = v.to_lowercase();
            !(v == "0" || v == "false" || v == "off")
        })
        .unwrap_or(false);
    let env_disable_skill = std::env::var("STAR_DISABLE_SKILL_TOOL")
        .ok()
        .map(|v| {
            let v = v.to_lowercase();
            !(v == "0" || v == "false" || v == "off")
        })
        .unwrap_or(false);
    let enable_skill_tool = (config.skills_support() || env_enable_skill) && !env_disable_skill;

    if config.recursion_depth == 0 && enable_skill_tool {
        // 消息总线：skill 的 `allowed-tools` / `disallowed-tools` 要写进
        // 策略引擎的 per-turn 表，走的是总线背后的 PolicyEngine。
        let mut skill_tool =
            SkillTool::new(client.clone(), config.clone()).with_message_bus(message_bus.clone());

        // 模型切换槽：skill 的 `model` frontmatter 走它。
        if let Some(cell) = config.runtime_model_switch_cell() {
            skill_tool = skill_tool.with_model_switch_cell(cell);
        }

        // 后台子代理执行器：skill 的 `context: fork` 要起隔离子代理。
        //
        // 与 `AgentTool` 用同一个 runner（`StarAgentRunner::shared`）——
        // 两处各建一个会让子代理的注册表分家，`SendMessage` 就找不到人了。
        // hub 同理从 config（RuntimeServices）取：fork 的 agent 也注册进
        // 同一个 hub，所以 lead 能 SendMessage 到 fork（设计文档 §2 断点 4）。
        let subagent_runner = crate::agent::StarAgentRunner::shared(client.clone(), config.clone());
        if let Some(queue) = config.runtime_notification_queue() {
            let mut fork_runner =
                crate::agent::subagent::runner::AsyncSubagentRunner::new(subagent_runner, queue);
            if let Some(hub) = config.runtime_agent_hub() {
                fork_runner = fork_runner.with_agent_hub(hub);
            }
            skill_tool = skill_tool.with_async_runner(Arc::new(fork_runner));
        }

        tool_registry.register_tool(Arc::new(skill_tool));
    } else if config.recursion_depth > 0 {
        crate::utils::logging::append_debug_log_line(
            "[SkillTool] Skipped registration for sub-agent to prevent recursion.",
        );
    } else {
        crate::utils::logging::append_debug_log_line(
            "[SkillTool] Disabled (set STAR_ENABLE_SKILL_TOOL=1 to enable).",
        );
    }
}

fn ensure_fallback_core_tools(
    config: &Arc<Config>,
    tool_registry: &Arc<ToolRegistry>,
    message_bus: &Arc<MessageBus>,
    global_state: &Arc<GlobalState>,
) {
    let registered_tools = tool_registry.get_function_declarations();
    let tool_names: Vec<String> = registered_tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect();
    crate::utils::logging::append_debug_log_line(&format!(
        "Registered tool list: {:?}",
        tool_names
    ));

    // Critical file tools - must always be available
    if !tool_names.iter().any(|name| name == "Read") {
        crate::utils::logging::append_debug_log_line(
            "Read/view_file missing, attempting manual registration.",
        );
        use crate::core::tools::ReadFileTool;
        tool_registry.register_tool(Arc::new(ReadFileTool::new(
            config.clone(),
            message_bus.clone(),
            global_state.clone(),
        )));
    }
    if !tool_names.iter().any(|name| name == "Write") {
        crate::utils::logging::append_debug_log_line(
            "Write missing, attempting manual registration.",
        );
        use crate::core::tools::WriteFileTool;
        tool_registry.register_tool(Arc::new(WriteFileTool::new(
            config.clone(),
            message_bus.clone(),
            global_state.clone(),
        )));
    }
    if !tool_names.iter().any(|name| name == "Edit") {
        crate::utils::logging::append_debug_log_line(
            "Edit/edit missing, attempting manual registration.",
        );
        use crate::core::tools::EditTool;
        tool_registry.register_tool(Arc::new(EditTool::new(
            config.clone(),
            message_bus.clone(),
            global_state.clone(),
        )));
    }

    // Critical search tools
    if !tool_names.iter().any(|name| name == "Grep") {
        crate::utils::logging::append_debug_log_line(
            "Grep missing, attempting manual registration.",
        );
        use crate::tools::SearchTool;
        tool_registry.register_tool(Arc::new(SearchTool::new_with_config(
            global_state.clone(),
            config,
        )));
    }

    // Other important tools
    if !tool_names.iter().any(|name| name == "ReadManyFiles") {
        crate::utils::logging::append_debug_log_line(
            "ReadManyFiles missing, attempting manual registration.",
        );
        use crate::core::tools::read_many::ReadManyFilesTool;
        tool_registry.register_tool(Arc::new(ReadManyFilesTool::new(
            config.clone(),
            global_state.clone(),
        )));
    }
    if !tool_names.iter().any(|name| name == "LS") {
        crate::utils::logging::append_debug_log_line(
            "ListDir (ListDirTool) missing, attempting manual registration.",
        );
        use crate::core::tools::ls::ListDirTool;
        tool_registry.register_tool(Arc::new(ListDirTool::with_base_dir(
            config.agent_working_dir().to_path_buf(),
        )));
    }
    if !tool_names.iter().any(|name| name == "Glob") {
        crate::utils::logging::append_debug_log_line(
            "Glob (GlobMatchTool) missing, attempting manual registration.",
        );
        use crate::core::tools::glob::GlobMatchTool;
        tool_registry.register_tool(Arc::new(GlobMatchTool::new(
            config.clone(),
            message_bus.clone(),
            global_state.clone(),
        )));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::ConfigParameters;
    use serde_json::json;

    /// 正常注册与缺名兜底必须使用同一契约，并共享搜索后的 read state 行为。
    #[tokio::test]
    async fn grep_fallback_matches_the_primary_schema_and_read_state() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("src/needle.rs");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(&source, "literal_needle(\n").unwrap();
        let mut primary_schema = None;
        for enabled in [true, false] {
            let config = Arc::new(Config::new(ConfigParameters {
                target_dir: temp.path().to_path_buf(),
                cwd: temp.path().to_path_buf(),
                core_tools: Some(if enabled { vec!["Grep".into()] } else { vec![] }),
                ..Default::default()
            }));
            let state = Arc::new(GlobalState::new());
            let bus = Arc::new(MessageBus::new(
                crate::core::policy::PolicyEngine::new(Default::default()),
                false,
            ));
            let registry = super::super::build_core_tool_registry(
                &config,
                config.clone(),
                bus.clone(),
                state.clone(),
            )
            .await
            .unwrap();
            assert_eq!(registry.get_tool("Grep").is_some(), enabled);
            ensure_fallback_core_tools(&config, &registry, &bus, &state);
            let tool = registry.get_tool("Grep").unwrap();
            let schema = tool.parameter_schema();
            if let Some(expected) = &primary_schema {
                assert_eq!(&schema, expected);
            } else {
                primary_schema = Some(schema);
            }
            let invocation = tool
                .create_invocation(json!({
                    "query": "literal_needle(",
                    "path": "src",
                    "regex": false,
                    "output_mode": "files_with_matches"
                }))
                .unwrap();
            let result = invocation.execute(None, None).await.unwrap();
            assert!(result.error.is_none(), "{:?}", result.error);
            assert!(result.output.contains("src/needle.rs"), "{}", result.output);
            assert!(
                !result.output.contains("literal_needle"),
                "{}",
                result.output
            );
            let key = crate::core::utils::paths::read_state_key(&source);
            assert!(state.read_file_state.read().await.contains_key(&key));
        }
    }
}
