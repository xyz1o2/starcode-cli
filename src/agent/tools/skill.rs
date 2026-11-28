use crate::agent::skills::{register_custom_subagents, SubAgentManager, SubTask};
use crate::core::tools::{
    BaseDeclarativeTool, Kind, ToolCallConfirmationDetails, ToolError, ToolInvocation,
    ToolLocation, ToolResult as CoreToolResult,
};

use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::Arc;

use crate::core::config::Config;
use crate::core::i18n;
use crate::llm::client::StarClient;

pub struct SkillTool {
    manager: Arc<SubAgentManager>,
    description: String,
    available_skill_names: Vec<String>,
    /// 项目根，用于统一 catalog 的技能发现。
    project_root: std::path::PathBuf,
    /// 消息总线 —— skill 的 `allowed-tools` / `disallowed-tools` 要写进
    /// 策略引擎（per-turn）。
    message_bus: Option<std::sync::Arc<crate::core::confirmation_bus::MessageBus>>,
    /// 运行中切模型的交接槽 —— skill 的 `model` 字段走它。
    model_switch_cell: Option<crate::agent::model_switch::ModelSwitchCell>,
    /// 后台子代理执行器 —— skill 的 `context: fork` 走它。
    async_runner: Option<std::sync::Arc<crate::agent::subagent::runner::AsyncSubagentRunner>>,
}

impl SkillTool {
    pub fn new(client: StarClient, config: Arc<Config>) -> Self {
        let mut manager = SubAgentManager::new();
        let mut sub_config = (*config).clone();
        sub_config.recursion_depth = sub_config.recursion_depth.saturating_add(1);
        let sub_config = Arc::new(sub_config);

        // 只注册**用户自定义** agent。
        //
        // 内置子代理（analyzer / editor / navigator / auto_fix）已于 2026-11-05
        // 下线 —— 它们的 Rust 实现已从 `src/agent/skills/` 删除。
        // 用户在 `.star/agents/` / `~/.starcode/agents/` 写的定义不受影响。
        let custom_defs = register_custom_subagents(&mut manager, client, sub_config.clone());
        let mut available_skill_names = manager.agent_ids();
        available_skill_names.sort();
        available_skill_names.dedup();
        let mut description = format!(
            "Execute a specialized skill. Available skills: {}. Use this tool to delegate complex tasks to specialized sub-agents.",
            available_skill_names.join(", ")
        );
        if !custom_defs.is_empty() {
            description.push_str(" Includes custom skills loaded from project/user .star/agents.");
        }

        // 统一 catalog 提供 Star 与 Claude 兼容目录中的 prompt 技能。
        // 只展示模型可调用的定义，调用 ID 与实际查找保持一致。
        let user_skills = list_model_callable_skills(&config.target_dir().clone());
        if !user_skills.is_empty() {
            let names: Vec<String> = user_skills.iter().map(|s| s.name.clone()).collect();
            description.push_str(&format!(
                " Prompt-based skills available: {}.",
                names.join(", ")
            ));
        }

        Self {
            manager: Arc::new(manager),
            description,
            available_skill_names: {
                available_skill_names.extend(user_skills.iter().map(|s| s.name.clone()));
                available_skill_names.sort();
                available_skill_names.dedup();
                available_skill_names
            },
            project_root: config.target_dir().clone(),
            message_bus: config.runtime_message_bus(),
            model_switch_cell: None,
            async_runner: None,
        }
    }

    fn extras(&self) -> Option<crate::core::tools::tools::ToolExtras> {
        Some(crate::core::tools::tools::ToolExtras::SkillNames(
            self.available_skill_names.clone(),
        ))
    }

    /// 当前可用的 skill 名字（用户自定义 agent + 用户 SKILL.md）。
    ///
    /// 自动触发器要用它判断「这个 skill 到底存不存在」——
    /// 内置 skill 下线后，无条件调 `Skill(skill="analyzer")` 只会白跑一轮
    /// 再报「No suitable agent」。
    pub fn available_skill_names(&self) -> Vec<String> {
        self.available_skill_names.clone()
    }

    /// 注入消息总线（`allowed-tools` 生效所必需）。
    pub fn with_message_bus(
        mut self,
        bus: std::sync::Arc<crate::core::confirmation_bus::MessageBus>,
    ) -> Self {
        self.message_bus = Some(bus);
        self
    }

    /// 注入模型切换槽（`model` 字段生效所必需）。
    pub fn with_model_switch_cell(
        mut self,
        cell: crate::agent::model_switch::ModelSwitchCell,
    ) -> Self {
        self.model_switch_cell = Some(cell);
        self
    }

    /// 注入后台子代理执行器（`context: fork` 生效所必需）。
    pub fn with_async_runner(
        mut self,
        runner: std::sync::Arc<crate::agent::subagent::runner::AsyncSubagentRunner>,
    ) -> Self {
        self.async_runner = Some(runner);
        self
    }
}

impl BaseDeclarativeTool for SkillTool {
    fn name(&self) -> &str {
        "Skill"
    }

    fn display_name(&self) -> &str {
        "Skill Tool"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn kind(&self) -> Kind {
        Kind::Execute
    }

    fn parameter_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "skill": {
                    "type": "string",
                    "description": format!(
                        "The name of the skill to execute (available: {})",
                        self.available_skill_names.join(", ")
                    )
                },
                "args": {
                    "type": ["object", "string", "array"],
                    "items": { "type": "string" },
                    "description": "Prompt skills accept a string or positional string array. Agent skills accept an object with objective, target and task_type.",
                    "properties": {
                        "objective": { "type": "string", "description": "The goal of the task" },
                        "task_type": { "type": "string", "description": "Type of task (analyze, edit, search, check, fix)" },
                        "target": { "type": "string", "description": "Target file or context" },
                        "params": { "type": "object", "description": "Additional parameters specific to the skill" }
                    }
                }
            },
            "required": ["skill"]
        })
    }

    fn create_invocation(
        &self,
        params: Value,
    ) -> Result<Box<dyn ToolInvocation>, Box<dyn std::error::Error + Send + Sync>> {
        let skill_name = params
            .get("skill")
            .and_then(|v| v.as_str())
            .ok_or_else(|| i18n::t1("tool.skill.missing_name"))?
            .to_string();
        let args = params.get("args").cloned().unwrap_or(json!({}));

        // 克隆管理器快照；调用来源只接受执行器后续注入。
        Ok(Box::new(SkillInvocation {
            manager: (*self.manager).clone(),
            skill_name,
            args,
            project_root: self.project_root.clone(),
            message_bus: self.message_bus.clone(),
            model_switch_cell: self.model_switch_cell.clone(),
            async_runner: self.async_runner.clone(),
            parent_thinking_effort: None,
            policy_identity: None,
            prepared: None,
            parent_tools: None,
            parent_excluded_tools: Vec::new(),
            parent_depth: 0,
            user_invoked: false,
        }))
    }
}

pub struct SkillInvocation {
    manager: SubAgentManager,
    skill_name: String,
    args: Value,
    /// 项目根 —— 用户自定义 SKILL.md 的查找位置。
    project_root: std::path::PathBuf,
    /// 消息总线（per-turn 工具策略）。
    message_bus: Option<std::sync::Arc<crate::core::confirmation_bus::MessageBus>>,
    /// 模型切换槽。
    model_switch_cell: Option<crate::agent::model_switch::ModelSwitchCell>,
    /// 后台子代理执行器（`context: fork`）。
    async_runner: Option<std::sync::Arc<crate::agent::subagent::runner::AsyncSubagentRunner>>,
    /// 调用方当前回合的冻结档位，只供 fork 继承。
    parent_thinking_effort: Option<crate::types::ThinkingEffort>,
    /// 执行器注入的调用方身份；不从共享注册工具的旧配置推导。
    policy_identity: Option<String>,
    prepared: Option<(
        crate::agent::skills::loader::SkillDefinition,
        crate::agent::skills::loader::PreparedSkillPrompt,
    )>,
    parent_tools: Option<Vec<String>>,
    parent_excluded_tools: Vec<String>,
    parent_depth: usize,
    /// 只能由可信执行器设置，模型参数不能改变调用来源。
    user_invoked: bool,
}

impl SkillInvocation {
    fn task(&self) -> SubTask {
        let mut task = SubTask::new(
            uuid::Uuid::new_v4().to_string(),
            self.args
                .get("objective")
                .and_then(Value::as_str)
                .unwrap_or(&self.skill_name)
                .to_owned(),
            self.args
                .get("task_type")
                .and_then(Value::as_str)
                .unwrap_or(&self.skill_name)
                .to_owned(),
            self.args
                .get("target")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        );
        if let Some(params) = self.args.get("params").and_then(Value::as_object) {
            for (key, value) in params {
                task = task.with_param(key.clone(), value.clone());
            }
        }
        task
    }
}

#[async_trait]
impl ToolInvocation for SkillInvocation {
    fn set_user_invoked(&mut self, user_invoked: bool) {
        self.user_invoked = user_invoked;
    }

    fn set_agent_parent_config(&mut self, config: &Config) {
        self.project_root = config
            .agent_working_dir
            .as_deref()
            .unwrap_or(config.target_dir())
            .to_owned();
        self.parent_tools = config.core_tools().map(<[String]>::to_vec);
        self.parent_excluded_tools = config.exclude_tools().unwrap_or_default().to_vec();
        self.parent_depth = config.recursion_depth;
    }

    fn preflight<'a>(
        &'a mut self,
        approval: &'a dyn crate::core::tools::tools::CommandApproval,
        signal: Option<&'a tokio_util::sync::CancellationToken>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            self.prepared = None;
            let mut skill = load_user_skill_from_dirs(&self.skill_name, &self.project_root).await;
            if skill.is_none() && !self.user_invoked {
                if self.manager.get_agent(&self.skill_name).is_some()
                    || self.manager.select_agent(&self.task()).is_some()
                {
                    return Ok(());
                }
                if self.skill_name.starts_with("http") || self.skill_name.starts_with("git@") {
                    skill = crate::agent::skills::loader::SkillLoader::load_skill_from_github(
                        &self.skill_name,
                        None,
                        approval,
                        signal,
                    )
                    .await?;
                } else {
                    let path = crate::core::utils::paths::resolve_tool_path(
                        &self.project_root,
                        &self.skill_name,
                    );
                    skill = crate::agent::skills::loader::SkillLoader::load_skill_from_file(&path)
                        .await;
                }
            }
            if let Some(skill) = skill {
                if self.user_invoked {
                    if !skill.metadata.user_may_invoke() {
                        return Err(i18n::t1("tool.skill.not_user_invocable")
                            .replace("{name}", &skill.name));
                    }
                } else if !skill.metadata.model_may_invoke() {
                    return Err(
                        i18n::t1("tool.skill.not_model_invocable").replace("{name}", &skill.name)
                    );
                }
                let prompt = crate::agent::skills::loader::PreparedSkillPrompt::prepare(
                    &skill,
                    &self.project_root,
                    approval,
                    signal,
                )
                .await?;
                self.prepared = Some((skill, prompt));
            } else if self.user_invoked {
                return Err(i18n::t1("tool.skill.unavailable").replace("{name}", &self.skill_name));
            }
            Ok(())
        })
    }

    fn set_agent_parent_identity(&mut self, identity: Option<String>) {
        self.policy_identity = identity;
    }

    fn set_agent_parent_client(&mut self, client: &StarClient) {
        self.async_runner = self
            .async_runner
            .as_ref()
            .map(|runner| Arc::new(runner.with_parent_client(client)));
    }

    fn set_agent_parent_thinking_effort(&mut self, effort: crate::types::ThinkingEffort) {
        self.parent_thinking_effort = Some(effort);
    }

    fn get_description(&self) -> String {
        format!("Executing skill: {}", self.skill_name)
    }

    fn tool_locations(&self) -> Vec<ToolLocation> {
        vec![]
    }

    fn execute(
        &self,
        signal: Option<&tokio_util::sync::CancellationToken>,
        update_output: Option<std::sync::Arc<dyn Fn(String) + Send + Sync>>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<CoreToolResult, Box<dyn std::error::Error>>>
                + Send
                + '_,
        >,
    > {
        let signal = signal.cloned();
        let manager = self.manager.clone();
        let skill_name = self.skill_name.clone();
        let args = self.args.clone();
        let update_output = update_output.clone();
        let message_bus = self.message_bus.clone();
        let model_switch_cell = self.model_switch_cell.clone();
        let async_runner = self.async_runner.clone();
        let parent_thinking_effort = self.parent_thinking_effort.clone();
        let policy_identity = self.policy_identity.clone();
        let prepared = self.prepared.clone();
        let parent_tools = self.parent_tools.clone();
        let parent_excluded_tools = self.parent_excluded_tools.clone();
        let parent_depth = self.parent_depth;
        let task = self.task();

        Box::pin(async move {
            if let Some(cb) = update_output.as_ref() {
                cb(format!("Running skill `{skill_name}`\n"));
            }

            // 已准备的目录技能优先；仅未命中时按 agent ID 和任务匹配回退。
            let agent = if prepared.is_some() {
                None
            } else if let Some(agent) = manager.get_agent(&skill_name) {
                Some(agent)
            } else {
                manager.select_agent(&task)
            };

            if let Some(agent) = agent {
                match agent.execute(task).await {
                    Ok(result) => {
                        let output = if result.success {
                            result.summary
                        } else {
                            format!(
                                "Skill execution failed: {}",
                                result.error.clone().unwrap_or_default()
                            )
                        };

                        let mut details = String::new();
                        if let Some(d) = result.details {
                            details.push_str(&format!("\nDetails:\n{}", d));
                        }
                        if let Some(data) = result.data {
                            details.push_str(&format!(
                                "\nData:\n{}",
                                serde_json::to_string_pretty(&data).unwrap_or_default()
                            ));
                        }

                        let final_output = format!("{}{}", output, details);
                        if let Some(cb) = update_output.as_ref() {
                            cb(format!("Skill `{}` completed\n", skill_name));
                        }

                        Ok(CoreToolResult {
                            llm_content: Some(final_output.clone()),
                            return_display: Some(final_output.clone()),
                            output: final_output,
                            error: if result.success {
                                None
                            } else {
                                Some(ToolError {
                                    error_type: "ExecutionFailed".to_string(),
                                    message: result.error.unwrap_or_default(),
                                })
                            },
                            data: None,
                        })
                    }
                    Err(e) => Ok(CoreToolResult {
                        llm_content: Some(format!("Skill execution error: {}", e)),
                        return_display: Some(format!("Skill execution error: {}", e)),
                        output: format!("Skill execution error: {}", e),
                        error: Some(ToolError {
                            error_type: "RuntimeError".to_string(),
                            message: e.to_string(),
                        }),
                        data: None,
                    }),
                }
            } else {
                // 执行 preflight 已审批的模板快照，不再扫描目录或重新解析命令。
                if let Some((skill, prepared_prompt)) = prepared {
                    let body = match prepared_prompt.render(signal.as_ref()).await {
                        Ok(body) => body,
                        Err(error) => return Ok(skill_error(error)),
                    };
                    let rendered_body =
                        crate::agent::skills::loader::SkillLoader::substitute_skill_arguments(
                            &body,
                            &skill.metadata.arguments,
                            &positional_args_from(&args),
                        );
                    if skill.metadata.is_forked() {
                        return run_skill_forked(
                            &skill,
                            rendered_body,
                            async_runner.as_ref(),
                            &skill_name,
                            parent_thinking_effort,
                            signal.as_ref(),
                            parent_tools,
                            parent_excluded_tools,
                            parent_depth,
                        )
                        .await;
                    }

                    // ── 应用 frontmatter 的运行时效果 ─────────────────────────
                    //
                    // `allowed-tools` / `disallowed-tools` 写进策略引擎的
                    // per-turn 表（下一条用户消息即清）；`model` 发布一次
                    // 模型切换（`execute_turn` 在下次 provider 请求前 drain）。
                    let effort = apply_skill_runtime_effects(
                        &skill,
                        message_bus.as_ref(),
                        model_switch_cell.as_ref(),
                        policy_identity.as_deref(),
                    )
                    .await;

                    // 正文属于执行数据，不放进可覆盖的文案模板；缺词典也不能吞掉技能。
                    let output = format!(
                        "{}\n\n<skill_sandbox name=\"{}\" source=\"{}\">\n{}\n</skill_sandbox>",
                        i18n::t1("tool.skill.loaded"),
                        skill.name,
                        skill.location,
                        rendered_body,
                    );

                    // 展示正文与模型协议分离；标记只用于目录技能，不能把 fork 结果误报为加载成功。
                    let mut data = serde_json::json!({"loaded_skill": skill.name});
                    if let Some(effort) = effort {
                        data["turn_thinking_effort"] = serde_json::json!(effort);
                    }
                    Ok(CoreToolResult {
                        llm_content: Some(output.clone()),
                        return_display: Some(rendered_body),
                        output,
                        error: None,
                        data: Some(data),
                    })
                } else {
                    let output = i18n::t1("tool.skill.no_agent").replace("{name}", &skill_name);
                    Ok(CoreToolResult {
                        llm_content: Some(output.clone()),
                        return_display: Some(output.clone()),
                        output: output.clone(),
                        error: Some(ToolError {
                            error_type: "NoAgent".to_string(),
                            message: output,
                        }),
                        data: None,
                    })
                }
            }
        })
    }
}

/// 从统一 catalog 精确查找调用 ID；显示名和不同分隔符不作为别名。
/// 根目录优先级与 disabled 遮蔽规则均由 catalog 维护。
async fn load_user_skill_from_dirs(
    name: &str,
    project_root: &std::path::Path,
) -> Option<crate::agent::skills::loader::SkillDefinition> {
    // 与广告和 slash 候选使用同一调用 ID，禁止以路径拼接猜测技能名。
    crate::agent::skills::catalog::discover_skills(project_root)
        .await
        .into_iter()
        .find(|skill| skill.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::tools::tools::{ApprovedCommand, CommandApproval};

    const FIXTURE_ID: &str = "catalog-preflight-fixture";

    struct ApprovalFixture {
        allow: bool,
        commands: std::sync::Mutex<Vec<String>>,
    }

    impl ApprovalFixture {
        fn new(allow: bool) -> Self {
            Self {
                allow,
                commands: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl CommandApproval for ApprovalFixture {
        async fn approve_command(
            &self,
            command: &str,
            cwd: &std::path::Path,
            _signal: Option<&tokio_util::sync::CancellationToken>,
        ) -> Result<ApprovedCommand, String> {
            self.commands.lock().expect("commands").push(command.into());
            if self.allow {
                Ok(ApprovedCommand::new(command.into(), cwd.to_owned()))
            } else {
                Err("fixture command refusal".into())
            }
        }
    }

    fn invocation_fixture(flags: &str, body: &str) -> (tempfile::TempDir, SkillTool) {
        let directory = tempfile::tempdir().expect("temporary project");
        let path = directory.path().join(".star/skills").join(FIXTURE_ID);
        std::fs::create_dir_all(&path).expect("skill directory");
        std::fs::write(
            path.join("SKILL.md"),
            format!("---\nname: Display Name\n{flags}---\n{body}"),
        )
        .expect("skill definition");
        let tool = SkillTool {
            manager: Arc::new(SubAgentManager::new()),
            description: String::new(),
            available_skill_names: vec![FIXTURE_ID.into()],
            project_root: directory.path().to_owned(),
            message_bus: None,
            model_switch_cell: None,
            async_runner: None,
        };
        (directory, tool)
    }

    #[tokio::test]
    async fn user_only_skill_executes_for_trusted_user_and_rejects_model() {
        let (_directory, tool) = invocation_fixture(
            "disable-model-invocation: true\n",
            "user-only body $ARGUMENTS",
        );
        let approval = ApprovalFixture::new(false);
        let mut model = tool
            .create_invocation(json!({"skill": FIXTURE_ID}))
            .expect("model invocation");
        assert_eq!(
            model
                .preflight(&approval, None)
                .await
                .expect_err("model denied"),
            i18n::t1("tool.skill.not_model_invocable").replace("{name}", FIXTURE_ID)
        );
        let mut user = tool
            .create_invocation(json!({"skill": FIXTURE_ID, "args": "trusted argument"}))
            .expect("user invocation");
        user.set_user_invoked(true);
        user.preflight(&approval, None).await.expect("user allowed");
        let result = user.execute(None, None).await.expect("execute user skill");
        assert!(result.error.is_none());
        assert!(result.output.contains("user-only body trusted argument"));
        assert!(result
            .output
            .contains(&format!("<skill_sandbox name=\"{FIXTURE_ID}\"")));
        assert_eq!(result.llm_content.as_deref(), Some(result.output.as_str()));
        assert_eq!(
            result.return_display.as_deref(),
            Some("user-only body trusted argument")
        );
        assert_eq!(result.data.as_ref().unwrap()["loaded_skill"], FIXTURE_ID);
        assert!(approval.commands.lock().expect("commands").is_empty());
    }

    #[tokio::test]
    async fn model_only_skill_rejects_user_and_executes_for_model() {
        let (_directory, tool) = invocation_fixture("user-invocable: false\n", "model-only body");
        let approval = ApprovalFixture::new(false);
        let mut user = tool
            .create_invocation(json!({"skill": FIXTURE_ID}))
            .expect("user invocation");
        user.set_user_invoked(true);
        assert_eq!(
            user.preflight(&approval, None)
                .await
                .expect_err("user denied"),
            i18n::t1("tool.skill.not_user_invocable").replace("{name}", FIXTURE_ID)
        );
        let mut model = tool
            .create_invocation(json!({"skill": FIXTURE_ID}))
            .expect("model invocation");
        model
            .preflight(&approval, None)
            .await
            .expect("model allowed");
        let result = model
            .execute(None, None)
            .await
            .expect("execute model skill");
        assert!(result.error.is_none());
        assert!(result.output.contains("model-only body"));
    }

    #[tokio::test]
    async fn model_arguments_cannot_forge_user_invocation() {
        let (_directory, tool) = invocation_fixture("disable-model-invocation: true\n", "body");
        let approval = ApprovalFixture::new(false);
        let mut invocation = tool
            .create_invocation(json!({
                "skill": FIXTURE_ID,
                "user_invoked": true,
                "args": {"user_invoked": true}
            }))
            .expect("untrusted invocation");
        assert_eq!(
            invocation
                .preflight(&approval, None)
                .await
                .expect_err("forgery denied"),
            i18n::t1("tool.skill.not_model_invocable").replace("{name}", FIXTURE_ID)
        );
    }

    struct UnexpectedAgent;

    #[async_trait]
    impl crate::agent::skills::SubAgent for UnexpectedAgent {
        fn id(&self) -> &str {
            FIXTURE_ID
        }

        fn name(&self) -> &str {
            "Unexpected custom agent"
        }

        fn capabilities(&self) -> Vec<String> {
            vec![FIXTURE_ID.into()]
        }

        async fn execute(
            &self,
            _task: SubTask,
        ) -> Result<crate::agent::skills::SubTaskResult, Box<dyn std::error::Error>> {
            panic!("prepared directory skill must take precedence over custom agent")
        }
    }

    #[tokio::test]
    async fn prepared_directory_skill_precedes_same_id_custom_agent() {
        let (_directory, mut tool) = invocation_fixture("", "directory skill wins");
        Arc::get_mut(&mut tool.manager)
            .expect("unshared manager")
            .register(Box::new(UnexpectedAgent));
        let mut invocation = tool
            .create_invocation(json!({"skill": FIXTURE_ID}))
            .expect("invocation");
        invocation
            .preflight(&ApprovalFixture::new(false), None)
            .await
            .expect("prepare directory skill");
        let result = invocation.execute(None, None).await.expect("execute");
        assert!(result.error.is_none());
        assert!(result.output.contains("directory skill wins"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn trusted_user_skill_still_requires_shell_approval_before_execution() {
        let (directory, tool) = invocation_fixture(
            "disable-model-invocation: true\n",
            "!(printf approved; touch approved-marker)",
        );
        let mut invocation = tool
            .create_invocation(json!({"skill": FIXTURE_ID}))
            .expect("invocation");
        invocation.set_user_invoked(true);
        let denied = ApprovalFixture::new(false);
        assert_eq!(
            invocation
                .preflight(&denied, None)
                .await
                .expect_err("shell refused"),
            "fixture command refusal"
        );
        assert!(!directory.path().join("approved-marker").exists());
        let approved = ApprovalFixture::new(true);
        invocation
            .preflight(&approved, None)
            .await
            .expect("shell approved");
        assert_eq!(
            *approved.commands.lock().expect("commands"),
            vec!["printf approved; touch approved-marker"]
        );
        assert!(!directory.path().join("approved-marker").exists());
        let result = invocation.execute(None, None).await.expect("execute");
        assert!(result.error.is_none());
        assert!(result.output.contains("approved"));
        assert!(directory.path().join("approved-marker").exists());
    }

    /// 项目 Star 目录中的用户自定义技能必须可发现。
    #[tokio::test]
    async fn a_user_defined_skill_is_found_in_the_project_skills_dir() {
        let dir = tempfile::tempdir().expect("tmp");
        let skills_dir = dir.path().join(".star").join("skills").join("review");
        std::fs::create_dir_all(&skills_dir).expect("mkdir");
        std::fs::write(
            skills_dir.join("SKILL.md"),
            "---\nname: review\ndescription: 审查代码\n---\n\n逐行审查。\n",
        )
        .expect("write");

        let found = load_user_skill_from_dirs("review", dir.path()).await;
        assert!(
            found.is_some(),
            "用户写的 .star/skills/review/SKILL.md 必须能被找到"
        );
        assert_eq!(found.expect("found").name, "review");
    }

    /// 调用 ID 必须精确匹配目录名，不能由显示名或分隔符变换推导。
    #[tokio::test]
    async fn a_skill_requires_its_exact_invocation_id() {
        let dir = tempfile::tempdir().expect("tmp");
        let skills_dir = dir.path().join(".star").join("skills").join("my_skill");
        std::fs::create_dir_all(&skills_dir).expect("mkdir");
        std::fs::write(
            skills_dir.join("SKILL.md"),
            "---\nname: Display Name\ndescription: d\n---\n\nbody\n",
        )
        .expect("write");

        assert!(
            load_user_skill_from_dirs("my-skill", dir.path())
                .await
                .is_none(),
            "my-skill 不能作为 my_skill 的别名"
        );
        assert!(
            load_user_skill_from_dirs("my_skill", dir.path())
                .await
                .is_some(),
            "my_skill 应该能命中目录 my_skill"
        );
        assert!(load_user_skill_from_dirs("Display Name", dir.path())
            .await
            .is_none());
        assert_eq!(
            load_user_skill_from_dirs("my_skill", dir.path())
                .await
                .expect("exact ID")
                .metadata
                .name,
            "Display Name"
        );
    }

    /// 单文件形态 `<name>.skill.md` 也要认。
    #[tokio::test]
    async fn a_flat_skill_file_is_found() {
        let dir = tempfile::tempdir().expect("tmp");
        let skills_dir = dir.path().join(".star").join("skills");
        std::fs::create_dir_all(&skills_dir).expect("mkdir");
        std::fs::write(
            skills_dir.join("audit.skill.md"),
            "---\nname: audit\ndescription: d\n---\n\nbody\n",
        )
        .expect("write");

        assert!(
            load_user_skill_from_dirs("audit", dir.path())
                .await
                .is_some(),
            ".star/skills/audit.skill.md 必须能被找到"
        );
    }

    /// 模型清单与异步查找必须使用相同调用 ID。
    #[tokio::test]
    async fn every_listed_skill_name_resolves_to_a_skill() {
        let dir = tempfile::tempdir().expect("tmp");
        let skills_dir = dir.path().join(".star").join("skills");
        std::fs::create_dir_all(skills_dir.join("review")).expect("mkdir");
        std::fs::write(
            skills_dir.join("review").join("SKILL.md"),
            "---
name: review\ndescription: d\n---\n\nbody\n",
        )
        .expect("write");
        std::fs::write(
            skills_dir.join("audit.skill.md"),
            "---\nname: audit\ndescription: d\n---\n\nbody\n",
        )
        .expect("write");

        let listed: Vec<String> = list_model_callable_skills(dir.path())
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert!(
            listed.contains(&"review".to_string()),
            "review 必须出现在清单里：{listed:?}"
        );
        assert!(
            listed.contains(&"audit".to_string()),
            "audit 必须出现在清单里：{listed:?}"
        );

        for name in &listed {
            assert!(
                load_user_skill_from_dirs(name, dir.path()).await.is_some(),
                "清单里的 `{name}` 必须能被找到（描述与查找必须一致）"
            );
        }
    }

    /// 扩展安装目录由 Storage 提供，并通过统一 catalog 接入查找。
    #[tokio::test]
    async fn an_extension_installed_skill_is_found() {
        let dir = tempfile::tempdir().expect("tmp");
        let ext_skills = dir.path().join(".star").join("extensions").join("skills");
        std::fs::create_dir_all(ext_skills.join("review")).expect("mkdir");
        std::fs::write(
            ext_skills.join("review").join("SKILL.md"),
            "---\nname: review\ndescription: d\n---\n\nbody\n",
        )
        .expect("write");

        let found = load_user_skill_from_dirs("review", dir.path()).await;
        assert!(
            found.is_some(),
            "扩展安装的 skill 必须能被找到（marketplace 装完就该能用）"
        );
        assert_eq!(found.expect("found").name, "review");
    }

    /// 扩展来源也要出现在**清单**里 —— 否则模型看不到它的存在。
    #[test]
    fn an_extension_installed_skill_is_listed() {
        let dir = tempfile::tempdir().expect("tmp");
        let ext_skills = dir.path().join(".star").join("extensions").join("skills");
        std::fs::create_dir_all(ext_skills.join("review")).expect("mkdir");
        std::fs::write(
            ext_skills.join("review").join("SKILL.md"),
            "---\nname: review\ndescription: d\n---\n\nbody\n",
        )
        .expect("write");

        let listed: Vec<String> = list_model_callable_skills(dir.path())
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert!(
            listed.contains(&"review".to_string()),
            "扩展装的 skill 必须出现在清单里：{listed:?}"
        );
    }

    /// 没有这个 skill 时返回 None（不 panic、不误报）。
    #[tokio::test]
    async fn a_missing_skill_resolves_to_none() {
        let dir = tempfile::tempdir().expect("tmp");
        assert!(load_user_skill_from_dirs("nope", dir.path())
            .await
            .is_none());
    }
}

/// 构造工具描述时同步读取 catalog，只展示模型可调用的 prompt 技能。
/// 与异步查找共用扫描规则，不创建或嵌套 runtime。
fn list_model_callable_skills(
    project_root: &std::path::Path,
) -> Vec<crate::agent::skills::loader::SkillDefinition> {
    crate::agent::skills::catalog::discover_skills_sync(project_root)
        .into_iter()
        .filter(|skill| skill.metadata.model_may_invoke())
        .collect()
}

/// 把 skill frontmatter 的**运行时**效果落到系统里。
///
/// 三个字段有运行时含义（其余字段要么是纯展示，要么本次不实现）：
///
/// - `allowed-tools` / `disallowed-tools` → 策略引擎的 per-turn 表。
///   **只到下一条用户消息为止**（Claude Code 语义：grant clears when you
///   send your next message）。写入的是 `PolicyEngine`，判定走
///   `PolicyEngine::check` —— 与用户写在 `settings.json` 里的 `allow` 规则
///   同一个入口，不会绕过 deny 规则。
///
/// - `model` → 发布一次模型切换。`execute_turn` 在每次 provider 请求前
///   drain 这个槽，所以效果是「本轮剩余部分用新模型」。
///   `inherit` 表示保持当前模型（Claude Code 的约定）。
///
/// - `effort` → 随工具结果交回当前 Agent，只覆盖当前逻辑回合；不写进程全局值。
///
/// `context: fork` 由调用方单独处理（要起子代理，不只是改状态）。
async fn apply_skill_runtime_effects(
    skill: &crate::agent::skills::loader::SkillDefinition,
    message_bus: Option<&std::sync::Arc<crate::core::confirmation_bus::MessageBus>>,
    model_switch_cell: Option<&crate::agent::model_switch::ModelSwitchCell>,
    policy_identity: Option<&str>,
) -> Option<crate::types::ThinkingEffort> {
    let meta = &skill.metadata;

    // ── allowed-tools / disallowed-tools ──────────────────────────
    if !meta.allowed_tools.is_empty() || !meta.disallowed_tools.is_empty() {
        if let Some(bus) = message_bus {
            bus.apply_turn_tool_policy_for(
                policy_identity,
                &meta.allowed_tools,
                &meta.disallowed_tools,
            )
            .await;
            crate::utils::logging::append_debug_log_line(&format!(
                "[Skill] `{}` applied turn tool policy: allowed={:?} disallowed={:?}",
                skill.name, meta.allowed_tools, meta.disallowed_tools
            ));
        } else {
            crate::utils::logging::append_debug_log_line(&format!(
                "[Skill] `{}` declares allowed-tools but no message bus is wired — \
                 the grant is not applied",
                skill.name
            ));
        }
    }

    // ── model ────────────────────────────────────────────────────
    if let Some(model) = meta.model.as_deref() {
        let trimmed = model.trim();
        // `inherit` = 保持当前模型（Claude Code 的约定）。
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("inherit") {
            if let Some(cell) = model_switch_cell {
                crate::agent::model_switch::publish(
                    cell,
                    crate::agent::model_switch::PendingModelSwitch {
                        model: trimmed.to_string(),
                        provider_id: None,
                    },
                )
                .await;
                crate::utils::logging::append_debug_log_line(&format!(
                    "[Skill] `{}` switched the rest of this turn to model `{trimmed}`",
                    skill.name
                ));
            }
        }
    }
    meta.effort
        .as_deref()
        .and_then(crate::types::ThinkingEffort::parse_skill_effort)
}

/// 在隔离子代理里跑一个 skill（`context: fork`）。
///
/// Claude Code 语义：
/// - skill 正文成为子代理的 prompt；子代理**看不到**当前对话历史，
///   所以 skill 必须自成一体。
/// - `agent` 指定子代理类型（默认 general-purpose）。
/// - `background` 指定是否后台运行（默认 true = 后台）。
///
/// 返回给模型的是「子代理跑完了」这件事，不是 skill 正文 —— 正文已经被
/// 子代理吃掉了，再塞回主上下文就是重复。
async fn run_skill_forked(
    skill: &crate::agent::skills::loader::SkillDefinition,
    prompt: String,
    async_runner: Option<&std::sync::Arc<crate::agent::subagent::runner::AsyncSubagentRunner>>,
    skill_name: &str,
    parent_thinking_effort: Option<crate::types::ThinkingEffort>,
    signal: Option<&tokio_util::sync::CancellationToken>,
    parent_tools: Option<Vec<String>>,
    parent_excluded_tools: Vec<String>,
    parent_depth: usize,
) -> Result<CoreToolResult, Box<dyn std::error::Error>> {
    let Some(runner) = async_runner else {
        let output = format!(
            "Skill `{}` requests `context: fork`, but no subagent runner is available \
             in this session. Run it without `context: fork`.",
            skill.name
        );
        return Ok(CoreToolResult {
            llm_content: Some(output.clone()),
            return_display: Some(output.clone()),
            output,
            error: Some(ToolError {
                error_type: "ForkUnavailable".to_string(),
                message: "no subagent runner available for context: fork".to_string(),
            }),
            data: None,
        });
    };

    // 子代理类型：`agent` 字段，缺省 general-purpose。
    let subagent_type = match skill.metadata.agent.as_deref() {
        Some(name) => serde_json::from_value::<crate::core::agents::SubagentType>(
            serde_json::Value::String(normalize_subagent_type_slug(name)),
        )
        .unwrap_or(crate::core::agents::SubagentType::GeneralPurpose),
        None => crate::core::agents::SubagentType::GeneralPurpose,
    };

    // 参数只在审批后的模板快照上展开，不会重新生成执行块。
    let mut request = crate::core::agents::SubAgentRequest::new(prompt)
        .with_subagent_type(subagent_type.clone())
        .with_parent_depth(parent_depth);
    let mut disallowed = parent_excluded_tools;
    disallowed.extend(skill.metadata.disallowed_tools.clone());
    request = request.with_disallowed_tools(disallowed);
    if !skill.metadata.allowed_tools.is_empty() {
        request.allowed_tools = skill.metadata.allowed_tools.clone();
    }
    request.parent_tools = parent_tools;
    request.model = skill.metadata.model.clone();
    request.effort = skill
        .metadata
        .effort
        .as_deref()
        .and_then(crate::types::ThinkingEffort::parse_skill_effort)
        .or(parent_thinking_effort);

    let type_label = subagent_type.user_facing_name().to_string();
    let description = format!("skill `{}`", skill.name);
    let agent_name = Some(skill_name.to_string());

    if skill.metadata.fork_in_background() {
        // 后台：立刻返回，结果随通知回流主会话。
        let launched = runner
            .spawn_background(request, agent_name, description, type_label)
            .await;
        let output = format!(
            "Skill `{}` is running in a forked subagent ({}). Its result will arrive \
             in this conversation when it finishes.",
            skill.name, launched.agent_id
        );
        Ok(CoreToolResult {
            llm_content: Some(output.clone()),
            return_display: Some(output.clone()),
            output,
            error: None,
            data: Some(serde_json::json!({
                "status": "fork_launched",
                "agent_id": launched.agent_id,
                "skill": skill.name,
            })),
        })
    } else {
        // 前台：本轮等结果。
        let result = runner
            .run_foreground_with_control(
                request,
                agent_name,
                description,
                type_label,
                signal.cloned(),
            )
            .await
            .map_err(|e| -> Box<dyn std::error::Error> { Box::new(e) })?;
        let output = if result.output.trim().is_empty() {
            format!("Skill `{}` finished with no output.", skill.name)
        } else {
            result.output.clone()
        };
        Ok(CoreToolResult {
            llm_content: Some(output.clone()),
            return_display: Some(output.clone()),
            output,
            error: None,
            data: Some(serde_json::json!({
                "status": "fork_completed",
                "skill": skill.name,
                "tool_use_count": result.tool_use_count,
                "total_tokens": result.total_tokens,
            })),
        })
    }
}

/// 把 frontmatter 里的 agent 名归一成 `SubagentType` 的 snake_case slug。
///
/// Claude Code 那边写的是 `Explore` / `Plan` / `general-purpose` 这种
/// 展示名，这里要转成 serde 能认的 slug（`explorer` / `general_purpose`）。
/// 归一本身收敛在 `SubagentType::from_name`（枚举自己是身份的唯一事实来源）；
/// 这里只保留"未识别时透传原名"的兜底，自定义 agent 靠它往下走。
fn normalize_subagent_type_slug(name: &str) -> String {
    crate::core::agents::SubagentType::from_name(name)
        .map(|t| t.as_str().to_string())
        .unwrap_or_else(|| name.trim().to_owned())
}

/// 按 frontmatter 声明替换参数；不解析或执行 shell 模板。
///
/// 位置参数从工具调用的 `args` 里取 —— CC 的约定是 `arguments` 声明的顺序
/// 对应位置参数的顺序（`arguments: [issue, branch]` → 第 1 个值给 `$issue`）。
///
/// `args` 的形状有两种：
/// - 字符串 → 整个当作 `$ARGUMENTS`（单参数 skill 的常见写法）
/// - 数组 → 按顺序映射到声明的参数名
fn render_skill_with_args(
    skill: &crate::agent::skills::loader::SkillDefinition,
    args: &serde_json::Value,
) -> String {
    let positional = positional_args_from(args);
    let body = skill.body.clone();
    crate::agent::skills::loader::SkillLoader::substitute_skill_arguments(
        &body,
        &skill.metadata.arguments,
        &positional,
    )
}

fn skill_error(message: String) -> CoreToolResult {
    CoreToolResult {
        llm_content: Some(message.clone()),
        return_display: Some(message.clone()),
        output: message.clone(),
        error: Some(ToolError {
            error_type: "SkillExecutionFailed".to_owned(),
            message,
        }),
        data: None,
    }
}

/// 从工具调用的 `args` 里取出位置参数（字符串数组）。
fn positional_args_from(args: &serde_json::Value) -> Vec<String> {
    match args {
        serde_json::Value::Array(items) => items
            .iter()
            .map(|item| match item {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .collect(),
        serde_json::Value::String(s) if !s.trim().is_empty() => vec![s.clone()],
        _ => Vec::new(),
    }
}

/// frontmatter 语义的端到端测试。
///
/// 这组测试走**生产接线**（真实的 `PolicyEngine` + `MessageBus`），
/// 验证的不是「解析出来了」而是「**真的生效了**」。
#[cfg(test)]
mod frontmatter_effects {
    use super::*;
    use crate::core::confirmation_bus::MessageBus;
    use crate::core::policy::{PolicyDecision, PolicyEngine};

    #[cfg(unix)]
    async fn skill_command_fixture() -> (
        tempfile::TempDir,
        std::path::PathBuf,
        crate::agent::tool_executor::ToolExecutor,
        Arc<MessageBus>,
        crate::types::StarToolCall,
    ) {
        let directory = tempfile::tempdir().expect("temporary skill project");
        let skill_path = directory.path().join(".star/skills/approval/SKILL.md");
        tokio::fs::create_dir_all(skill_path.parent().expect("skill directory"))
            .await
            .expect("create skill directory");
        tokio::fs::write(&skill_path, "---\nname: approval\narguments:\n  - value\n---\n!(printf original; touch approved) $value").await.expect("write skill fixture");
        let config = Arc::new(Config::new(crate::core::config::ConfigParameters {
            target_dir: directory.path().to_owned(),
            cwd: directory.path().to_owned(),
            ..Default::default()
        }));
        let client = StarClient::new("", None, None, None, None);
        let bus = bus();
        bus.apply_turn_tool_policy(&["Skill".to_owned()], &[]).await;
        let registry = Arc::new(crate::core::tools::tool_registry::ToolRegistry::new(
            config.clone(),
        ));
        registry.register_tool(Arc::new(crate::core::tools::shell::ShellTool::new(
            config.clone(),
            None,
        )));
        registry.register_tool(Arc::new(SkillTool {
            manager: Arc::new(SubAgentManager::new()),
            description: "local fixture".into(),
            available_skill_names: vec!["approval".into()],
            project_root: directory.path().to_owned(),
            message_bus: Some(bus.clone()),
            model_switch_cell: None,
            async_runner: None,
        }));
        let executor = crate::agent::tool_executor::ToolExecutor::new(
            client,
            registry,
            Some(bus.clone()),
            config,
        );
        let call = crate::types::StarToolCall {
            id: "skill-command".into(),
            call_type: "function".into(),
            function: crate::types::StarToolCallFunction {
                name: "Skill".into(),
                arguments: json!({"skill": "approval", "args": ["!(touch injected)"]}).to_string(),
            },
        };
        (directory, skill_path, executor, bus, call)
    }

    #[cfg(unix)]
    async fn next_bash_confirmation(
        receiver: &mut tokio::sync::broadcast::Receiver<
            crate::core::confirmation_bus::types::Message,
        >,
    ) -> String {
        use crate::core::confirmation_bus::types::Message;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Message::ToolConfirmationRequest(request) =
                    receiver.recv().await.expect("confirmation bus")
                {
                    assert_eq!(request.tool_call.name, "Bash");
                    assert_eq!(
                        request.tool_call.args.expect("Bash arguments")["command"],
                        "printf original; touch approved"
                    );
                    return request.correlation_id;
                }
            }
        })
        .await
        .expect("inline Bash command must request approval")
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn live_skill_executes_approved_snapshot_not_edited_template_or_args() {
        use crate::core::confirmation_bus::types::{Message, ToolConfirmationResponse};
        use crate::types::ToolConfirmationOutcome;
        let (directory, skill_path, executor, bus, call) = skill_command_fixture().await;
        let mut receiver = bus.subscribe();
        let responder = async {
            let id = next_bash_confirmation(&mut receiver).await;
            assert!(!directory.path().join("approved").exists());
            tokio::fs::write(&skill_path, "---\nname: approval\n---\n!(touch modified)")
                .await
                .expect("edit pending template");
            bus.publish(Message::ToolConfirmationResponse(
                ToolConfirmationResponse::from_user_decision(
                    id,
                    ToolConfirmationOutcome::ProceedOnce,
                    None,
                ),
            ))
            .await
            .expect("approve snapshot");
        };
        let (result, ()) = tokio::join!(executor.execute(&call, None, None), responder);
        assert!(result.success, "{result:?}");
        assert!(result
            .output
            .as_deref()
            .is_some_and(|output| output.contains("original !(touch injected)")));
        assert!(directory.path().join("approved").exists());
        assert!(!directory.path().join("modified").exists());
        assert!(!directory.path().join("injected").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn live_skill_refusal_cancellation_and_plan_do_not_execute_commands() {
        use crate::core::confirmation_bus::types::{Message, ToolConfirmationResponse};
        use crate::core::policy::types::ApprovalMode;
        use crate::types::ToolConfirmationOutcome;
        let (directory, _, executor, bus, call) = skill_command_fixture().await;
        let mut receiver = bus.subscribe();
        let responder = async {
            let id = next_bash_confirmation(&mut receiver).await;
            bus.publish(Message::ToolConfirmationResponse(
                ToolConfirmationResponse::from_user_decision(
                    id,
                    ToolConfirmationOutcome::Cancel,
                    None,
                ),
            ))
            .await
            .expect("refuse command");
        };
        let (result, ()) = tokio::join!(executor.execute(&call, None, None), responder);
        assert!(!result.success, "{result:?}");
        let cancel = tokio_util::sync::CancellationToken::new();
        let mut receiver = bus.subscribe();
        let responder = async {
            next_bash_confirmation(&mut receiver).await;
            cancel.cancel();
        };
        let (result, ()) = tokio::join!(
            executor.execute(&call, None, Some(cancel.clone())),
            responder
        );
        assert!(!result.success, "{result:?}");
        bus.set_approval_mode(ApprovalMode::Plan).await;
        let result = executor.execute(&call, None, None).await;
        assert!(!result.success, "{result:?}");
        assert!(!directory.path().join("approved").exists());
        assert!(!directory.path().join("injected").exists());
    }

    fn bus() -> std::sync::Arc<MessageBus> {
        std::sync::Arc::new(MessageBus::new(
            PolicyEngine::new(Default::default()),
            false,
        ))
    }

    fn call(name: &str) -> crate::core::policy::FunctionCall {
        crate::core::policy::FunctionCall {
            name: name.to_string(),
            args: Some(serde_json::json!({})),
            read_only: None,
        }
    }

    /// `allowed-tools` → 该工具本轮免确认。
    ///
    /// 走真实的 `MessageBus` → `PolicyEngine::check` 路径 ——
    /// 不是直接调 `apply_turn_tool_policy`（那会绕开接线）。
    #[tokio::test]
    async fn allowed_tools_take_effect_through_the_message_bus() {
        let bus = bus();
        bus.apply_turn_tool_policy(&["Bash".to_string()], &[]).await;

        let decision = bus.check_tool_policy(&call("Bash"), None).await.decision;
        assert_eq!(
            decision,
            PolicyDecision::Allow,
            "skill 的 allowed-tools 应当真的让 Bash 免确认"
        );

        // 不在名单里的照常要确认。
        let decision = bus.check_tool_policy(&call("Write"), None).await.decision;
        assert_eq!(
            decision,
            PolicyDecision::AskUser,
            "不在名单里的工具必须照常弹确认"
        );
    }

    /// 下一条用户消息 → 授权清空（生产路径上由 `agent_run` 调用）。
    #[tokio::test]
    async fn the_grant_is_cleared_for_the_next_user_message() {
        let bus = bus();
        bus.apply_turn_tool_policy(&["Bash".to_string()], &[]).await;
        assert_eq!(
            bus.check_tool_policy(&call("Bash"), None).await.decision,
            PolicyDecision::Allow
        );

        bus.clear_turn_tool_policy().await;

        assert_eq!(
            bus.check_tool_policy(&call("Bash"), None).await.decision,
            PolicyDecision::AskUser,
            "下一条用户消息后授权必须失效"
        );
    }

    /// `disallowed-tools` → 本轮禁用，且压过「本会话总是允许」。
    #[tokio::test]
    async fn disallowed_tools_take_effect_through_the_message_bus() {
        let bus = bus();
        bus.apply_turn_tool_policy(&[], &["AskUserQuestion".to_string()])
            .await;

        let decision = bus
            .check_tool_policy(&call("AskUserQuestion"), None)
            .await
            .decision;
        assert!(
            matches!(decision, PolicyDecision::DenyWithReason(_)),
            "disallowed-tools 里的工具本轮必须被拒，实际 {decision:?}"
        );
    }

    /// `disable-model-invocation` 的 skill 不进模型的可用清单。
    ///
    /// 这是「模型看不到它，也就不会想去调它」的那一层。
    #[test]
    fn a_gated_skill_is_not_offered_to_the_model() {
        let dir = tempfile::tempdir().expect("tmp");
        let skills_dir = dir.path().join(".star").join("skills");

        std::fs::create_dir_all(skills_dir.join("open_skill")).expect("mkdir");
        std::fs::write(
            skills_dir.join("open_skill").join("SKILL.md"),
            "---\nname: open_skill\ndescription: d\n---\n\nbody\n",
        )
        .expect("write");

        std::fs::create_dir_all(skills_dir.join("gated")).expect("mkdir");
        std::fs::write(
            skills_dir.join("gated").join("SKILL.md"),
            "---\nname: gated\ndescription: d\ndisable-model-invocation: true\n---\n\nbody\n",
        )
        .expect("write");

        let listed = list_model_callable_skills(dir.path());
        let names: Vec<&str> = listed.iter().map(|s| s.name.as_str()).collect();
        assert!(
            names.contains(&"open_skill"),
            "普通 skill 必须在清单里：{names:?}"
        );
        assert!(
            !names.contains(&"gated"),
            "disable-model-invocation 的 skill 不该出现在模型清单里：{names:?}"
        );
    }

    /// `agent:` 字段 → 子代理类型。
    ///
    /// CC 那边写的是展示名（`Explore` / `Plan` / `general-purpose`），
    /// 这里要归一成 `SubagentType` 的 serde slug。
    #[test]
    fn the_agent_field_maps_to_a_subagent_type() {
        assert_eq!(normalize_subagent_type_slug("Explore"), "explorer");
        assert_eq!(
            normalize_subagent_type_slug("general-purpose"),
            "general_purpose"
        );
        assert_eq!(
            normalize_subagent_type_slug("Code Reviewer"),
            "code_reviewer"
        );
        // 归一后的 slug 必须能被 serde 认出来。
        let parsed: Result<crate::core::agents::SubagentType, _> = serde_json::from_value(
            serde_json::Value::String(normalize_subagent_type_slug("Explore")),
        );
        assert!(parsed.is_ok(), "归一后的 slug 必须是合法变体");
    }

    /// `model: inherit` → 不换模型（CC 的约定）。
    #[tokio::test]
    async fn model_inherit_does_not_switch() {
        let cell = crate::agent::model_switch::new_cell();
        let skill = crate::agent::skills::loader::SkillDefinition {
            name: "s".to_string(),
            description: String::new(),
            location: "/tmp/s".to_string(),
            body: "body".to_string(),
            disabled: false,
            version: None,
            metadata: {
                let mut meta = crate::agent::skills::loader::SkillMetadata::default();
                meta.model = Some("inherit".to_string());
                meta
            },
        };

        apply_skill_runtime_effects(&skill, None, Some(&cell), None).await;

        assert!(
            crate::agent::model_switch::take(&cell).await.is_none(),
            "`inherit` 不该发布模型切换"
        );
    }

    /// `model: gpt-4o` → 发布一次模型切换（本轮剩余部分生效）。
    #[tokio::test]
    async fn a_model_field_publishes_a_switch() {
        let cell = crate::agent::model_switch::new_cell();
        let skill = crate::agent::skills::loader::SkillDefinition {
            name: "s".to_string(),
            description: String::new(),
            location: "/tmp/s".to_string(),
            body: "body".to_string(),
            disabled: false,
            version: None,
            metadata: {
                let mut meta = crate::agent::skills::loader::SkillMetadata::default();
                meta.model = Some("gpt-4o".to_string());
                meta
            },
        };

        apply_skill_runtime_effects(&skill, None, Some(&cell), None).await;

        let pending = crate::agent::model_switch::take(&cell).await;
        assert!(pending.is_some(), "`model` 字段必须发布一次模型切换");
        assert_eq!(pending.expect("pending").model, "gpt-4o");
    }

    /// effort 由调用方接收，解析不修改其他 Agent 所见的全局档位。
    #[tokio::test]
    async fn an_effort_field_returns_a_local_override() {
        let before = crate::llm::thinking::current_effort();
        let skill = crate::agent::skills::loader::SkillDefinition {
            name: "s".to_string(),
            description: String::new(),
            location: "/tmp/s".to_string(),
            body: "body".to_string(),
            disabled: false,
            version: None,
            metadata: {
                let mut meta = crate::agent::skills::loader::SkillMetadata::default();
                meta.effort = Some("high".to_string());
                meta
            },
        };

        let effort = apply_skill_runtime_effects(&skill, None, None, None).await;
        assert_eq!(effort, Some(crate::types::ThinkingEffort::High));
        assert_eq!(crate::llm::thinking::current_effort(), before);
    }
}
