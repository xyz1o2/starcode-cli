//! 动态工作流：Node 执行控制流，Rust 经真实 ToolExecutor 调度工具。
//!
//! 每次运行拥有私有产物目录；仅 Agent 成功结果允许恢复重放，普通工具只记执行意图。
//! 宿主负责取消、排空、并发及排除确认等待的执行预算；中间结果不进入父会话。

#[path = "workflow_bridge.rs"]
mod bridge;

use super::{WorkflowInvocation, WorkflowProcessGroup};
use crate::core::confirmation_bus::confirmation_budget::ConfirmationBudget;
use crate::core::i18n;
use crate::core::tools::tools::{ToolError, ToolResult};
use bridge::{Backend, Call, Catalog, ToolSpec};
use futures::{future::BoxFuture, stream::FuturesUnordered, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::BTreeMap, path::Path, sync::Arc};
use tokio::io::{AsyncWriteExt, BufReader};

const MAX_CALLS: usize = 64;
const RUNTIME: &str = include_str!("workflow_runtime.cjs");

struct Bridge {
    backend: Backend,
    catalog: Catalog,
    budget: Arc<ConfirmationBudget>,
}

impl From<Backend> for Bridge {
    fn from(backend: Backend) -> Self {
        Self {
            backend,
            catalog: Catalog::new(),
            budget: Arc::new(ConfirmationBudget::default()),
        }
    }
}

#[derive(Deserialize, Serialize)]
struct ToolStep {
    name: String,
    key: String,
    read_only: bool,
    state: String,
}

struct CompletedCall {
    id: Value,
    label: String,
    key: String,
    agent: bool,
    result: Result<Value, String>,
}

#[derive(Default, Deserialize, Serialize)]
struct Journal {
    version: u32,
    context: String,
    calls: BTreeMap<String, CachedCall>,
    #[serde(default)]
    tool_steps: BTreeMap<String, ToolStep>,
    status: String,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
struct CachedCall {
    key: String,
    value: Value,
}

fn digest(value: &Value) -> String {
    crate::core::utils::paths::sha256_hex(value.to_string().as_bytes())
}

async fn save_journal(root: &Path, journal: &Journal) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(journal).map_err(|e| e.to_string())?;
    let tmp = root.join(format!("journal-{}.tmp", uuid::Uuid::new_v4()));
    bridge::private_file(&tmp, &bytes).await?;
    tokio::fs::rename(&tmp, root.join("journal.json"))
        .await
        .map_err(|e| format!("Failed to publish workflow journal: {e}"))
}

fn agent_arguments(message: &Value) -> Result<(String, String, Value, Option<Value>), String> {
    let prompt = message["prompt"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or("agent prompt must be nonempty")?;
    let options = message["opts"]
        .as_object()
        .ok_or("agent options must be an object")?;
    for key in options.keys() {
        if ![
            "label",
            "phase",
            "model",
            "effort",
            "subagent_type",
            "max_rounds",
            "schema",
            "isolation",
        ]
        .contains(&key.as_str())
        {
            return Err(format!("Unsupported agent option: {key}"));
        }
    }
    let label = options
        .get("label")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or("agent requires a unique nonempty label")?
        .to_owned();
    let schema = options.get("schema").cloned();
    if let Some(schema) = &schema {
        jsonschema::validator_for(schema).map_err(|e| format!("Invalid agent schema: {e}"))?;
    }
    let mut arguments = json!({"prompt": prompt, "description": label, "background": false});
    for key in [
        "model",
        "effort",
        "subagent_type",
        "max_rounds",
        "isolation",
    ] {
        if let Some(value) = options.get(key) {
            arguments[key] = value.clone();
        }
    }
    let key = digest(&json!({"prompt": prompt, "options": options}));
    if let Some(schema) = &schema {
        arguments["prompt"] = Value::String(format!(
            "{prompt}\n\nReturn only a JSON value matching this schema:\n{schema}"
        ));
    }
    Ok((label, key, arguments, schema))
}

fn parse_agent_output(output: String, schema: Option<&Value>) -> Result<Value, String> {
    let Some(schema) = schema else {
        return Ok(Value::String(output));
    };
    let value: Value = serde_json::from_str(output.trim())
        .map_err(|e| format!("Agent did not return valid JSON: {e}"))?;
    let validator = jsonschema::validator_for(schema).map_err(|e| e.to_string())?;
    if let Err(error) = validator.validate(&value) {
        return Err(format!("Agent output does not match schema: {error}"));
    }
    Ok(value)
}

pub(super) async fn execute(
    invocation: &WorkflowInvocation,
    signal: Option<tokio_util::sync::CancellationToken>,
    update: Option<Arc<dyn Fn(String) + Send + Sync>>,
) -> Result<ToolResult, String> {
    let params = &invocation.params;
    let config = invocation.config.clone();
    let client = invocation
        .parent_client
        .clone()
        .ok_or("Dynamic workflows require the calling agent client")?;
    let parent_effort = invocation.parent_effort.clone();
    let parent_identity = invocation.parent_identity.clone();
    let registry = config
        .runtime_tool_registry()
        .ok_or_else(|| i18n::t1("workflow.dynamic.registry_missing"))?;
    let bus = config
        .runtime_message_bus()
        .ok_or_else(|| i18n::t1("workflow.dynamic.bus_missing"))?;
    // 固定本次运行的实例映射，避免排队时插件替换导致 schema/只读声明与执行体不一致。
    let registry = Arc::new(registry.fork_for_agent(config.clone()));
    let allowed = |name: &str| {
        config
            .core_tools()
            .is_none_or(|tools| tools.iter().any(|t| t.eq_ignore_ascii_case(name)))
            && !config
                .exclude_tools()
                .is_some_and(|tools| tools.iter().any(|t| t.eq_ignore_ascii_case(name)))
    };
    let catalog: Catalog = registry
        .get_all_tool_entries()
        .into_iter()
        .filter(|(name, _, _)| allowed(name))
        .map(|(name, _, parameters)| {
            let read_only = registry
                .get_tool(&name)
                .is_some_and(|tool| tool.is_read_only());
            (
                name,
                ToolSpec {
                    parameters,
                    read_only,
                },
            )
        })
        .collect();
    let agent_allowed = allowed("Agent") && registry.get_tool("Agent").is_some();
    let budget = Arc::new(ConfirmationBudget::default());
    let parent_context = invocation.parent_context.clone().unwrap_or_default();
    let make_executor = |agent: bool| {
        let mut local_config = (*config).clone();
        local_config.agent_identity = parent_identity.clone();
        if agent {
            // 仅旧 agent() 路径保留历史递归边界，普通 tool() 不凭空增加深度。
            local_config.recursion_depth = local_config.recursion_depth.saturating_add(1);
        }
        let mut executor = crate::agent::tool_executor::ToolExecutor::new(
            client.clone(),
            registry.clone(),
            Some(bus.clone()),
            Arc::new(local_config),
        );
        if !agent {
            executor.disable_read_only_tool_cache();
        }
        executor.set_confirmation_budget(budget.clone());
        executor.set_agent_parent_context(&parent_context);
        executor.set_agent_parent_client(&client);
        if let Some(effort) = invocation.parent_effort.clone() {
            executor.set_agent_parent_thinking_effort(effort);
        }
        Arc::new(executor)
    };
    let executor = make_executor(false);
    let agent_executor = make_executor(true);
    let cancel = signal.unwrap_or_default().child_token();
    let backend_cancel = cancel.clone();
    let backend: Backend = Arc::new(move |request| {
        let executor = if request.agent {
            agent_executor.clone()
        } else {
            executor.clone()
        };
        let cancel = backend_cancel.clone();
        Box::pin(async move {
            if request.agent && !agent_allowed {
                return Err(i18n::t1("workflow.dynamic.restricted_tool").replace("{tool}", "Agent"));
            }
            if cancel.is_cancelled() {
                return Err(i18n::t1("workflow.dynamic.cancelled"));
            }
            let call = crate::types::StarToolCall {
                id: format!("workflow-call-{}", uuid::Uuid::new_v4()),
                call_type: "function".into(),
                function: crate::types::StarToolCallFunction {
                    name: request.name,
                    arguments: request.arguments.to_string(),
                },
            };
            let result = executor.execute(&call, None, Some(cancel)).await;
            if !result.success {
                return Err(result
                    .error
                    .or(result.output)
                    .unwrap_or_else(|| i18n::t1("workflow.dynamic.call_failed")));
            }
            let output = result.llm_content.or(result.output).unwrap_or_default();
            if request.agent {
                Ok(Value::String(output))
            } else {
                Ok(json!({"output":output,"data":result.data}))
            }
        })
    });
    let workflows = config.storage().project_workflows_dir();
    let source = match (&params.script, &params.workflow) {
        (Some(source), None) => source.clone(),
        (None, Some(name)) => {
            super::validate_workflow_name(name)?;
            tokio::fs::read_to_string(workflows.join(format!("{name}.js")))
                .await
                .map_err(|e| e.to_string())?
        }
        _ => return Err("Provide exactly one of script or workflow".into()),
    };
    let context = digest(
        &json!({"project": config.target_dir(), "model": client.model,
        "provider": client.provider_id, "endpoint": client.base_url, "effort": parent_effort,
        "identity": parent_identity, "depth": config.recursion_depth,
        "tools": registry.get_function_declarations().iter().map(|d| (&d.name, &d.parameters)).collect::<Vec<_>>(),
        "core_tools": config.core_tools(), "exclude_tools": config.exclude_tools(),
        "script": crate::core::utils::paths::sha256_hex(source.as_bytes()), "args": params.args}),
    );
    run(
        &workflows.join("runs"),
        config.target_dir(),
        source,
        params.args.clone().unwrap_or(Value::Null),
        params.resume_from_run_id.as_deref(),
        context,
        params.max_concurrency.unwrap_or(4),
        params.timeout_secs.unwrap_or(300),
        cancel,
        Bridge {
            backend,
            catalog,
            budget,
        },
        update,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run(
    runs: &Path,
    cwd: &Path,
    script: String,
    args: Value,
    resume: Option<&str>,
    context: String,
    concurrency: usize,
    timeout_secs: u64,
    cancel: tokio_util::sync::CancellationToken,
    bridge: Bridge,
    update: Option<Arc<dyn Fn(String) + Send + Sync>>,
) -> Result<ToolResult, String> {
    if !(1..=16).contains(&concurrency) || !(1..=1800).contains(&timeout_secs) {
        return Err("max_concurrency must be 1..16 and timeout_secs must be 1..1800".into());
    }
    if script.len() > 524288 {
        return Err("Workflow script exceeds 512 KiB".into());
    }
    if cancel.is_cancelled() {
        return Err("Workflow cancelled before launch".into());
    }
    let mut journal = Journal {
        version: 2,
        context: context.clone(),
        status: "running".into(),
        ..Default::default()
    };
    if let Some(id) = resume {
        uuid::Uuid::parse_str(id).map_err(|_| "Invalid workflow run ID")?;
        let bytes = tokio::fs::read(runs.join(id).join("journal.json"))
            .await
            .map_err(|e| format!("Cannot read workflow journal: {e}"))?;
        let previous: Journal =
            serde_json::from_slice(&bytes).map_err(|e| format!("Invalid workflow journal: {e}"))?;
        if !matches!(previous.version, 1 | 2) {
            return Err("Unsupported workflow journal version".into());
        }
        // 即使脚本或输入已经改变，也不能借 context 不匹配绕过潜在副作用的保护。
        if previous.tool_steps.values().any(|step| !step.read_only) {
            return Err(i18n::t1("workflow.dynamic.resume_side_effect"));
        }
        if previous.context == context {
            journal.calls = previous.calls;
        }
    }
    let run_id = uuid::Uuid::new_v4().to_string();
    let root = runs.join(&run_id);
    tokio::fs::create_dir_all(&root)
        .await
        .map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))
            .await
            .map_err(|e| e.to_string())?;
    }
    bridge::private_file(&root.join("script.js"), script.as_bytes()).await?;
    bridge::private_file(&root.join("args.json"), args.to_string().as_bytes()).await?;
    save_journal(&root, &journal).await?;
    if let Some(update) = &update {
        update(format!("Workflow run: {run_id}"));
    }

    let result = drive(
        cwd,
        script,
        args,
        concurrency,
        timeout_secs,
        &cancel,
        bridge,
        &root,
        &mut journal,
        update,
    )
    .await;
    let result = match result {
        Ok(value) => bridge::bounded_value(&root, "result", value, bridge::MAX_RESULT_BYTES).await,
        Err(error) => Err(error),
    };
    let result = match result {
        Ok(value) => Ok(value),
        Err(error) => Err(bridge::bounded_error(&root, error)
            .await
            .unwrap_or_else(|_| i18n::t1("workflow.dynamic.artifact_failed"))),
    };
    // 失败时也保留已落盘的成功 Agent 调用；普通工具始终不缓存输出。
    journal.status = if result.is_ok() {
        "completed"
    } else if journal.status == "cancelled" {
        "cancelled"
    } else {
        "failed"
    }
    .into();
    journal.error = result.as_ref().err().cloned();
    save_journal(&root, &journal).await?;
    let data = json!({"run_id": run_id, "status": journal.status, "result": result.as_ref().ok(), "journal": root.join("journal.json")});
    match result {
        Ok(value) => Ok(ToolResult {
            output: value.to_string(),
            llm_content: Some(data.to_string()),
            return_display: Some(format!("Workflow {run_id} completed")),
            error: None,
            data: Some(data),
        }),
        Err(error) => Ok(ToolResult {
            output: format!("Workflow {run_id} failed: {error}"),
            llm_content: Some(data.to_string()),
            return_display: None,
            error: Some(ToolError {
                error_type: "workflow_error".into(),
                message: error,
            }),
            data: Some(data),
        }),
    }
}

struct QueuedCall {
    id: Value,
    label: String,
    key: String,
    request: Call,
    schema: Option<Value>,
    shared: bool,
}

async fn record_completed(
    root: &Path,
    journal: &mut Journal,
    call: &CompletedCall,
) -> Result<(), String> {
    if call.agent {
        if let Ok(value) = &call.result {
            journal.calls.insert(
                call.label.clone(),
                CachedCall {
                    key: call.key.clone(),
                    value: value.clone(),
                },
            );
        }
    } else if let Some(step) = journal.tool_steps.get_mut(&call.label) {
        step.state = if call.result.is_ok() {
            "completed"
        } else {
            "failed"
        }
        .into();
    }
    save_journal(root, journal).await
}

async fn dispatch(
    queued: QueuedCall,
    backend: Backend,
    semaphore: Arc<tokio::sync::Semaphore>,
    scheduling: Arc<tokio::sync::RwLock<()>>,
    cancel: tokio_util::sync::CancellationToken,
    root: std::path::PathBuf,
) -> CompletedCall {
    let QueuedCall {
        id,
        label,
        key,
        request,
        schema,
        shared,
    } = queued;
    let agent = request.agent;
    let result = async {
        // Agent 不是只读工具：共享侧仅保留 Agent 间既有并发，并与普通写调用互斥。
        let _read = if shared {
            Some(tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(i18n::t1("workflow.dynamic.cancelled")),
                lock = scheduling.clone().read_owned() => lock,
            })
        } else {
            None
        };
        let _write = if !shared {
            Some(tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(i18n::t1("workflow.dynamic.cancelled")),
                lock = scheduling.write_owned() => lock,
            })
        } else {
            None
        };
        let _permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(i18n::t1("workflow.dynamic.cancelled")),
            permit = semaphore.acquire_owned() => permit.map_err(|e| e.to_string())?,
        };
        if cancel.is_cancelled() {
            return Err(i18n::t1("workflow.dynamic.cancelled"));
        }
        // 已进入真实执行器后只传递取消，不通过 drop future 跳过其收尾。
        let value = backend(request).await?;
        if cancel.is_cancelled() {
            return Err(i18n::t1("workflow.dynamic.cancelled"));
        }
        let value = if agent {
            let text = value
                .as_str()
                .ok_or_else(|| i18n::t1("workflow.dynamic.invalid_agent_result"))?;
            parse_agent_output(text.to_owned(), schema.as_ref())?
        } else {
            value
        };
        bridge::bounded_value(&root, "intermediate", value, bridge::MAX_INTERMEDIATE_BYTES).await
    }
    .await;
    let result = match result {
        Ok(value) => Ok(value),
        Err(error) => Err(bridge::bounded_error(&root, error)
            .await
            .unwrap_or_else(|_| i18n::t1("workflow.dynamic.artifact_failed"))),
    };
    CompletedCall {
        id,
        label,
        key,
        agent,
        result,
    }
}

#[allow(clippy::too_many_arguments)]
async fn drive(
    cwd: &Path,
    script: String,
    args: Value,
    concurrency: usize,
    timeout_secs: u64,
    cancel: &tokio_util::sync::CancellationToken,
    bridge: Bridge,
    root: &Path,
    journal: &mut Journal,
    update: Option<Arc<dyn Fn(String) + Send + Sync>>,
) -> Result<Value, String> {
    let initial = json!({"script":script,"args":args,
        "unawaited_error":i18n::t1("workflow.dynamic.unfinished")});
    let mut initial = serde_json::to_vec(&initial).map_err(|error| error.to_string())?;
    initial.push(b'\n');
    if initial.len() > bridge::MAX_PROTOCOL_BYTES {
        let path = root.join(format!(
            "protocol-input-overflow-{}.json",
            uuid::Uuid::new_v4()
        ));
        bridge::private_file(&path, &initial).await?;
        return Err(i18n::t1("workflow.dynamic.protocol_limit")
            .replace("{bytes}", &initial.len().to_string())
            .replace("{path}", &path.to_string_lossy()));
    }
    let mut command = tokio::process::Command::new("node");
    command
        .args(["--eval", RUNTIME])
        .current_dir(cwd)
        .env_remove("NODE_OPTIONS")
        .env_remove("NODE_PATH")
        .kill_on_drop(true)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command
        .spawn()
        .map_err(|e| format!("Dynamic workflows require Node.js on PATH: {e}"))?;
    let mut group = Some(WorkflowProcessGroup {
        #[cfg(unix)]
        id: child.id().ok_or("Workflow child PID missing")?,
        armed: true,
    });
    let mut stdin = child.stdin.take().ok_or("Workflow stdin missing")?;
    let stdout = child.stdout.take().ok_or("Workflow stdout missing")?;
    let mut stderr = child.stderr.take().ok_or("Workflow stderr missing")?;
    let stderr_task = tokio::spawn(async move {
        // stderr 不参与协议或模型输出，持续排空而不无界积累。
        let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
    });
    let reader_root = root.to_owned();
    let (messages_tx, mut messages) = tokio::sync::mpsc::channel(1);
    let stdout_task = tokio::spawn(async move {
        let mut reader = BufReader::new(stdout);
        loop {
            let message = bridge::read_message(&mut reader, &reader_root).await;
            let terminal = !matches!(&message, Ok(Some(_)));
            if messages_tx.send(message).await.is_err() || terminal {
                break;
            }
        }
    });
    let semaphore = Arc::new(tokio::sync::Semaphore::new(concurrency));
    let scheduling = Arc::new(tokio::sync::RwLock::new(()));
    let mut calls = FuturesUnordered::<BoxFuture<'static, CompletedCall>>::new();
    let mut labels = std::collections::HashSet::new();
    let mut ids = std::collections::HashSet::new();
    let budget = bridge
        .budget
        .exhausted_after(std::time::Duration::from_secs(timeout_secs));
    tokio::pin!(budget);
    let mut execution = async {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(i18n::t1("workflow.dynamic.cancelled")),
            _ = &mut budget => return Err(i18n::t1("workflow.dynamic.timeout")),
            result = stdin.write_all(&initial) => result.map_err(|e| e.to_string())?,
        };
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(i18n::t1("workflow.dynamic.cancelled")),
                _ = &mut budget => return Err(i18n::t1("workflow.dynamic.timeout")),
                completed = calls.next(), if !calls.is_empty() => {
                    let completed = completed.ok_or_else(|| i18n::t1("workflow.dynamic.missing_call"))?;
                    record_completed(root, journal, &completed).await?;
                    let response = match completed.result {
                        Ok(value) => json!({"id":completed.id,"value":value}),
                        Err(error) => json!({"id":completed.id,"error":error}),
                    };
                    let bytes = format!("{response}\n");
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(i18n::t1("workflow.dynamic.cancelled")),
                        _ = &mut budget => return Err(i18n::t1("workflow.dynamic.timeout")),
                        result = stdin.write_all(bytes.as_bytes()) => result.map_err(|e| e.to_string())?,
                    };
                }
                message = messages.recv() => {
                    let message = message.ok_or_else(|| i18n::t1("workflow.dynamic.no_result"))??
                        .ok_or_else(|| i18n::t1("workflow.dynamic.no_result"))?;
                    match message["type"].as_str() {
                        Some(kind @ ("agent" | "tool")) => {
                            let agent = kind == "agent";
                            let (name, label, key, arguments, schema, shared) = if agent {
                                let (label, key, arguments, schema) = agent_arguments(&message)?;
                                ("Agent".to_owned(), label, key, arguments, schema, true)
                            } else {
                                let tool = bridge::tool_arguments(&message, &bridge.catalog)?;
                                let key = digest(&json!({"name":tool.name,"params":tool.arguments,
                                    "label":tool.label,"context":journal.context}));
                                (tool.name, tool.label, key, tool.arguments, None, tool.read_only)
                            };
                            let id = message["id"].as_u64()
                                .filter(|id| *id <= 9_007_199_254_740_991)
                                .ok_or_else(|| i18n::t1("workflow.dynamic.invalid_id"))?;
                            if !ids.insert(id) || !labels.insert(label.clone()) || labels.len() > MAX_CALLS {
                                return Err(i18n::t1("workflow.dynamic.duplicate_call"));
                            }
                            if let Some(cached) = journal.calls.get(&label).filter(|c| agent && c.key == key) {
                                let value = bridge::bounded_value(root, "intermediate", cached.value.clone(), bridge::MAX_INTERMEDIATE_BYTES).await?;
                                let bytes = format!("{}\n", json!({"id":id,"value":value}));
                                tokio::select! {
                                    biased;
                                    _ = cancel.cancelled() => return Err(i18n::t1("workflow.dynamic.cancelled")),
                                    _ = &mut budget => return Err(i18n::t1("workflow.dynamic.timeout")),
                                    result = stdin.write_all(bytes.as_bytes()) => result.map_err(|e| e.to_string())?,
                                };
                                continue;
                            }
                            if !agent {
                                // 派发前持久化意图；排队或崩溃的未知状态同样保守阻止副作用恢复。
                                journal.tool_steps.insert(label.clone(), ToolStep {
                                    name: name.clone(), key: key.clone(), read_only: shared, state: "pending".into(),
                                });
                                save_journal(root, journal).await?;
                            }
                            let queued = QueuedCall { id: json!(id), label, key,
                                request: Call { name, arguments, agent }, schema, shared };
                            calls.push(Box::pin(dispatch(queued, bridge.backend.clone(), semaphore.clone(),
                                scheduling.clone(), cancel.clone(), root.to_owned())));
                        }
                        Some("phase") | Some("log") => { if let Some(update) = &update { update(message.to_string()); } }
                        Some("result") => {
                            if !calls.is_empty() { return Err(i18n::t1("workflow.dynamic.unfinished")); }
                            return Ok(message["value"].clone());
                        }
                        Some("error") => return Err(message["error"].as_str()
                            .map(str::to_owned).unwrap_or_else(|| i18n::t1("workflow.dynamic.script_failed"))),
                        _ => return Err(i18n::t1("workflow.dynamic.unsupported_message")),
                    }
                }
            }
        }
    }.await;
    if execution.is_err() {
        // 先记录取消来源；内部失败清理不能伪装成用户取消。
        if cancel.is_cancelled() {
            journal.status = "cancelled".into();
        }
        cancel.cancel();
        drop(group.take());
        let _ = child.start_kill();
    }
    // 不丢弃已派发 future；即使 journal 写入失败也排空全部调用。
    while let Some(completed) = calls.next().await {
        if let Err(error) = record_completed(root, journal, &completed).await {
            if execution.is_ok() {
                execution = Err(error);
            }
        }
    }
    drop(stdin);
    if execution.is_ok() {
        let exited = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                journal.status = "cancelled".into();
                Err(i18n::t1("workflow.dynamic.cancelled"))
            },
            _ = &mut budget => Err(i18n::t1("workflow.dynamic.timeout")),
            status = child.wait() => status.map_err(|e| e.to_string()).and_then(|status| {
                if status.success() { Ok(()) }
                else { Err(i18n::t1("workflow.dynamic.exit_status").replace("{status}", &status.to_string())) }
            }),
        };
        if let Err(error) = exited {
            execution = Err(error);
        }
    }
    if execution.is_err() {
        cancel.cancel();
        drop(group.take());
        let _ = child.kill().await;
    }
    // 成功也清除同进程组的遗留子进程；根 Node 已退出，不再需要保留组。
    drop(group.take());
    let _ = child.wait().await;
    stdout_task.abort();
    stderr_task.abort();
    let _ = stdout_task.await;
    let _ = stderr_task.await;
    execution
}

#[cfg(test)]
#[path = "workflow_tool_tests.rs"]
mod tool_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::AsyncReadExt;

    struct LocalHttp {
        endpoint: String,
        requests: Arc<tokio::sync::Mutex<Vec<Value>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for LocalHttp {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl LocalHttp {
        async fn start() -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
            let requests = Arc::new(tokio::sync::Mutex::new(Vec::new()));
            let captured = requests.clone();
            let task = tokio::spawn(async move {
                loop {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut bytes = Vec::new();
                    let mut buffer = [0; 4096];
                    let request = loop {
                        let count = socket.read(&mut buffer).await.unwrap();
                        assert!(count > 0, "HTTP request ended before its body");
                        bytes.extend_from_slice(&buffer[..count]);
                        if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                            let headers = String::from_utf8_lossy(&bytes[..end]);
                            assert!(headers.starts_with("POST /v1/chat/completions "));
                            assert!(
                                headers.lines().any(|line| {
                                    line.split_once(':').is_some_and(|(name, value)| {
                                        name.eq_ignore_ascii_case("authorization")
                                            && value.trim() == "Bearer workflow-local-key"
                                    })
                                }),
                                "HTTP must use the fixture credential"
                            );
                            let length = headers
                                .lines()
                                .find_map(|line| {
                                    let (name, value) = line.split_once(':')?;
                                    name.eq_ignore_ascii_case("content-length")
                                        .then(|| value.trim().parse::<usize>().unwrap())
                                })
                                .unwrap();
                            if bytes.len() >= end + 4 + length {
                                break serde_json::from_slice::<Value>(
                                    &bytes[end + 4..end + 4 + length],
                                )
                                .unwrap();
                            }
                        }
                    };
                    let prompt = request["messages"].to_string();
                    // auto-plan 的非流式 planner 请求不应计入 agent 样本。
                    if request["stream"] != true {
                        let completion = json!({
                            "id": "planner",
                            "object": "chat.completion",
                            "created": 0,
                            "model": "planner",
                            "choices": [{
                                "index": 0,
                                "message": {"role": "assistant", "content": ""},
                                "finish_reason": "stop"
                            }],
                            "usage": {"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0}
                        })
                        .to_string();
                        socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", completion.len(), completion).as_bytes()).await.unwrap();
                        continue;
                    }
                    let answer = if prompt.contains("invalid-schema-task") {
                        r#"{"count":"wrong type"}"#
                    } else if prompt.contains("structured-task") {
                        r#"{"count":7}"#
                    } else {
                        "override answer"
                    };
                    captured.lock().await.push(request);
                    let frame = json!({"object":"chat.completion.chunk", "choices":[{"index":0,"delta":{"content":answer}}]});
                    let body = format!("data: {frame}\n\ndata: {{\"object\":\"chat.completion.chunk\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n");
                    socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
                }
            });
            Self {
                endpoint,
                requests,
                task,
            }
        }
    }

    fn workflow_executor(
        root: &Path,
        endpoint: &str,
        agent_decision: crate::core::policy::PolicyDecision,
    ) -> (
        Arc<crate::core::config::Config>,
        crate::agent::tool_executor::ToolExecutor,
    ) {
        use crate::core::{
            config::{Config, ConfigParameters, RuntimeServices},
            confirmation_bus::MessageBus,
            policy::{PolicyEngine, PolicyEngineConfig},
            state::GlobalState,
            tools::ToolRegistry,
        };
        use crate::llm::client::StarClient;

        let mut config = Config::new(ConfigParameters {
            target_dir: root.to_owned(),
            cwd: root.to_owned(),
            core_tools: Some(vec!["Agent".into()]),
            approval_mode: Some(crate::core::policy::ApprovalMode::Default),
            mcp_enabled: Some(false),
            enable_agents: Some(false),
            enable_hooks: Some(false),
            headless: Some(true),
            ..Default::default()
        });
        // 显式内存规则只放行工作流；内部 Agent 仍经过同一条真实权限门。
        use crate::core::policy::settings_rules::{PermissionRuleSpec, SettingsPermissions};
        let mut policy = PolicyEngine::new(PolicyEngineConfig {
            non_interactive: Some(true),
            ..Default::default()
        });
        let mut permissions = SettingsPermissions::default();
        permissions
            .allow
            .push(PermissionRuleSpec::parse("WorkflowTool").unwrap());
        let agent_rule = PermissionRuleSpec::parse("Agent").unwrap();
        match agent_decision {
            crate::core::policy::PolicyDecision::Allow => permissions.allow.push(agent_rule),
            crate::core::policy::PolicyDecision::Deny => permissions.deny.push(agent_rule),
            other => panic!("unsupported workflow fixture decision: {other:?}"),
        }
        policy.set_settings_permissions(permissions);
        let bus = Arc::new(MessageBus::new(policy, false));
        let global = Arc::new(GlobalState::new());
        config.install_runtime_services(RuntimeServices::new(
            None,
            bus.clone(),
            None,
            global.clone(),
        ));
        let registry = Arc::new(ToolRegistry::new(Arc::new(config.clone())));
        config.install_runtime_services(RuntimeServices::new(
            Some(registry.clone()),
            bus.clone(),
            None,
            global,
        ));
        let config = Arc::new(config);
        // 注册时的旧客户端不可被工作流或共享 AgentTool 错当成当前调用方。
        let stale = StarClient::new(
            "workflow-local-key",
            Some("stale-model".into()),
            Some("http://127.0.0.1:1/v1".into()),
            Some(true),
            Some("local-test".into()),
        );
        crate::core::config::runtime_bootstrap::build_agent_runtime_artifacts(&stale, &config);
        let current = StarClient::new(
            "workflow-local-key",
            Some("gpt-5-workflow-current".into()),
            Some(endpoint.into()),
            Some(true),
            Some("local-test".into()),
        );
        let executor = crate::agent::tool_executor::ToolExecutor::new(
            stale,
            registry,
            Some(bus),
            config.clone(),
        );
        executor.set_agent_parent_client(&current);
        executor.set_agent_parent_thinking_effort(crate::types::ThinkingEffort::Low);
        executor.set_agent_parent_context(&[crate::types::StarMessage::user(
            "workflow-parent-context",
        )]);
        (config, executor)
    }

    fn workflow_call(arguments: Value) -> crate::types::StarToolCall {
        crate::types::StarToolCall {
            id: uuid::Uuid::new_v4().to_string(),
            call_type: "function".into(),
            function: crate::types::StarToolCallFunction {
                name: "WorkflowTool".into(),
                arguments: arguments.to_string(),
            },
        }
    }

    #[tokio::test]
    async fn production_chain_inherits_http_settings_validates_schema_and_resumes() {
        tokio::time::timeout(std::time::Duration::from_secs(40), async {
            let directory = tempfile::tempdir().unwrap();
            let http = LocalHttp::start().await;
            let (config, executor) = workflow_executor(
                directory.path(),
                &http.endpoint,
                crate::core::policy::PolicyDecision::Allow,
            );
            let script = r#"
const values = await parallel([
  () => agent("structured-task", { label: "structured", max_rounds: 2,
    schema: { type: "object", properties: { count: { type: "integer" } }, required: ["count"] } }),
  () => agent("override-task", { label: "override", max_rounds: 2,
    model: "gpt-5-workflow-override", effort: "high" }),
]);
return { count: values[0].count, text: values[1], args };
"#;
            let args = json!({"input": 42});
            let first = executor
                .execute(
                    &workflow_call(json!({"script":script, "args":args})),
                    None,
                    None,
                )
                .await;
            assert!(first.success, "{first:?}");
            let data = first.data.unwrap();
            assert_eq!(data["status"], "completed");
            assert_eq!(
                data["result"],
                json!({"count":7,"text":"override answer","args":args})
            );
            let id = data["run_id"].as_str().unwrap();
            let journal_path = config
                .storage()
                .project_workflows_dir()
                .join("runs")
                .join(id)
                .join("journal.json");
            let before = tokio::fs::read(&journal_path).await.unwrap();
            let journal: Value = serde_json::from_slice(&before).unwrap();
            assert_eq!(journal["calls"]["structured"]["value"], json!({"count":7}));
            let requests = http.requests.lock().await.clone();
            assert_eq!(
                requests.len(),
                2,
                "both agents must reach the local HTTP server"
            );
            for (prompt, model, effort) in [
                ("structured-task", "gpt-5-workflow-current", "low"),
                ("override-task", "gpt-5-workflow-override", "high"),
            ] {
                let request = requests
                    .iter()
                    .find(|r| r["messages"].to_string().contains(prompt))
                    .unwrap();
                assert_eq!(request["model"], model);
                assert_eq!(request["reasoning_effort"], effort);
                assert!(
                    !request["messages"]
                        .to_string()
                        .contains("workflow-parent-context"),
                    "普通同步 Agent 不应继承 fork 专用父上下文"
                );
            }
            assert_eq!(
                config.runtime_message_bus().unwrap().approval_mode().await,
                crate::core::policy::ApprovalMode::Default,
                "the child workflow must not mutate the caller approval mode"
            );
            let resumed = executor
                .execute(
                    &workflow_call(json!({"script":script, "args":args,
                "resume_from_run_id":id})),
                    None,
                    None,
                )
                .await;
            assert!(resumed.success, "{resumed:?}");
            let resumed_data = resumed.data.unwrap();
            assert_ne!(resumed_data["run_id"], id);
            assert_eq!(resumed_data["result"], data["result"]);
            let resumed_journal: Value = serde_json::from_slice(
                &tokio::fs::read(resumed_data["journal"].as_str().unwrap())
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(resumed_journal["context"], journal["context"]);
            assert_eq!(resumed_journal["calls"], journal["calls"]);
            let resumed_requests = http.requests.lock().await.clone();
            assert_eq!(
                resumed_requests.len(),
                2,
                "resume must not repeat HTTP calls: {resumed_requests:?}"
            );
            assert_eq!(tokio::fs::read(journal_path).await.unwrap(), before);

            let invalid = executor
                .execute(
                    &workflow_call(json!({"script":r#"
return await agent("invalid-schema-task", { label: "invalid", max_rounds: 2,
  schema: { type: "object", properties: { count: { type: "integer" } }, required: ["count"] } });
"#})),
                    None,
                    None,
                )
                .await;
            assert!(!invalid.success, "schema mismatch must fail: {invalid:?}");
            assert!(invalid.error.unwrap().contains("does not match schema"));
            let failed = invalid.data.unwrap();
            assert_eq!(failed["status"], "failed");
            let journal: Value = serde_json::from_slice(
                &tokio::fs::read(failed["journal"].as_str().unwrap())
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(
                journal["calls"],
                json!({}),
                "invalid structured output must not be cached"
            );
            assert_eq!(http.requests.lock().await.len(), 3);
            assert!(!http.task.is_finished(), "HTTP fixture must remain healthy");
        })
        .await
        .expect("workflow production HTTP regression must finish");
    }

    #[tokio::test]
    async fn production_chain_obeys_agent_denial_before_http_dispatch() {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let directory = tempfile::tempdir().unwrap();
            let http = LocalHttp::start().await;
            let (_, executor) = workflow_executor(
                directory.path(),
                &http.endpoint,
                crate::core::policy::PolicyDecision::Deny,
            );
            let result = executor
                .execute(
                    &workflow_call(json!({"script":
                r#"return await agent("must-not-dispatch", { label: "denied" });"#})),
                    None,
                    None,
                )
                .await;
            assert!(
                !result.success,
                "Agent denial must propagate through workflow: {result:?}"
            );
            let data = result.data.unwrap();
            assert_eq!(data["status"], "failed");
            let journal: Value = serde_json::from_slice(
                &tokio::fs::read(data["journal"].as_str().unwrap())
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert!(journal["error"]
                .as_str()
                .unwrap()
                .to_lowercase()
                .contains("denied"));
            assert_eq!(journal["calls"], json!({}));
            assert!(
                http.requests.lock().await.is_empty(),
                "denied Agent must not reach HTTP"
            );
            assert!(!http.task.is_finished(), "HTTP fixture must remain healthy");
        })
        .await
        .expect("workflow denied Agent regression must finish");
    }

    #[tokio::test]
    async fn external_cancellation_is_distinct_from_failure_cleanup_in_the_journal() {
        let directory = tempfile::tempdir().unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        let backend_cancel = cancel.clone();
        let backend: Backend = Arc::new(move |_| {
            let cancel = backend_cancel.clone();
            Box::pin(async move {
                cancel.cancel();
                Err("agent interrupted".into())
            })
        });
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            run(
                directory.path(),
                directory.path(),
                r#"return await agent("interrupt", { label: "interrupt" });"#.into(),
                Value::Null,
                None,
                "cancellation-context".into(),
                1,
                3,
                cancel,
                backend.into(),
                None,
            ),
        )
        .await
        .expect("workflow cancellation must finish")
        .unwrap();
        assert!(result.error.is_some());
        let data = result.data.unwrap();
        assert_eq!(data["status"], "cancelled");
        let journal: Value = serde_json::from_slice(
            &tokio::fs::read(data["journal"].as_str().unwrap())
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(journal["status"], "cancelled");
        assert_eq!(journal["calls"], json!({}));
    }

    fn local_backend(calls: Arc<AtomicUsize>) -> Backend {
        Arc::new(move |request| {
            let calls = calls.clone();
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(request.arguments["prompt"].clone())
            })
        })
    }

    async fn run_script(
        runs: &Path,
        script: &str,
        resume: Option<&str>,
        backend: Backend,
    ) -> ToolResult {
        run(
            runs,
            runs,
            script.to_owned(),
            json!({"key": "value"}),
            resume,
            "test-context".into(),
            2,
            10,
            tokio_util::sync::CancellationToken::new(),
            backend.into(),
            None,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn agent_parallel_pipeline_and_resume_reuse_successful_calls() {
        if std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let runs = dir.path().join("runs");
        let calls = Arc::new(AtomicUsize::new(0));
        let script = r#"
export const meta = { name: "local", description: "test" };
const values = await parallel([
  () => agent("first", { label: "first" }),
  () => agent("second", { label: "second" }),
]);
const output = await pipeline(values, async (value) => value.toUpperCase());
return { values, output, args };
"#;
        let first = run_script(&runs, script, None, local_backend(calls.clone())).await;
        assert!(first.error.is_none(), "{:?}", first.error);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let data = first.data.unwrap();
        let run_id = data["run_id"].as_str().unwrap();
        let journal_path = runs.join(run_id).join("journal.json");
        assert!(journal_path.exists());

        let resumed = run_script(&runs, script, Some(run_id), local_backend(calls.clone())).await;
        assert!(resumed.error.is_none(), "{:?}", resumed.error);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "resume must not repeat successful agent calls"
        );
        let result: Value = serde_json::from_str(&resumed.output).unwrap();
        assert_eq!(result["output"], json!(["FIRST", "SECOND"]));
        assert_eq!(result["args"]["key"], "value");
    }

    #[tokio::test]
    async fn changed_script_does_not_reuse_old_journal_entries() {
        if std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let runs = dir.path().join("runs");
        let calls = Arc::new(AtomicUsize::new(0));
        let first = run_script(
            &runs,
            r#"const value = await agent("old", { label: "same" }); return value;"#,
            None,
            local_backend(calls.clone()),
        )
        .await;
        let run_id = first.data.unwrap()["run_id"].as_str().unwrap().to_owned();
        let next = run_script(
            &runs,
            r#"const value = await agent("new", { label: "same" }); return value;"#,
            Some(&run_id),
            local_backend(calls.clone()),
        )
        .await;
        assert!(next.error.is_none(), "{:?}", next.error);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(next.output, "\"new\"");
    }

    #[test]
    fn agent_options_require_stable_labels_and_reject_unknown_fields() {
        let missing = json!({"type":"agent", "prompt":"x", "opts":{}});
        assert!(agent_arguments(&missing).unwrap_err().contains("label"));
        let unknown = json!({"type":"agent", "prompt":"x", "opts":{"label":"x", "shell":"rm"}});
        assert!(agent_arguments(&unknown)
            .unwrap_err()
            .contains("Unsupported"));
    }
}
