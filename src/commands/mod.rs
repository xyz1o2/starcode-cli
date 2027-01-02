mod activity;
mod agent_team_presets;
mod agent_team_render;
mod agent_team_support;
pub mod agents;
pub mod chat;
pub mod compat;
pub mod config;
pub mod connect;
pub mod core;
pub mod doctor;
pub mod evolve;

pub mod execution;
pub mod extended;
pub mod extension;
pub mod features;
pub mod fewer_permissions;
pub mod git;
pub mod hooks;
pub mod import;
pub mod init;

pub mod goal_loop;
pub mod loop_cmd;
pub mod mcp;
pub mod memory;
pub mod model;
pub mod parity;
pub mod permissions;
pub mod plan;
pub mod plugin;
pub(crate) mod prompt;
pub mod provider;
pub mod remote;
pub mod skill_doctor;
pub mod skills;
pub mod system;
pub mod team_onboarding;
pub mod test;
pub mod tools;
pub mod utility;

use clap::{FromArgMatches, Subcommand};
use execution::{CommandContext, CommandResult};

macro_rules! simple_command_wrapper {
    ($fn_name:ident, $cmd_name:literal, $cmd_ty:path, $executor:path) => {
        async fn $fn_name(ctx: CommandContext<'_>, args: Vec<String>) -> CommandResult {
            let cmd = clap::Command::new($cmd_name);
            let cmd = <$cmd_ty>::augment_subcommands(cmd);

            let cli_args = std::iter::once($cmd_name.to_string()).chain(args.into_iter());

            match cmd.try_get_matches_from(cli_args) {
                Ok(matches) => {
                    let parsed =
                        <$cmd_ty>::from_arg_matches(&matches).map_err(|e| e.to_string())?;
                    $executor(ctx, parsed).await.map_err(|e| e.to_string())?;
                    Ok(())
                }
                Err(e) => {
                    ctx.state.chat_history.push(crate::types::ChatEntry {
                        is_streaming: Some(false),
                        ..crate::types::ChatEntry::assistant(e.render().to_string())
                    });
                    Ok(())
                }
            }
        }
    };
}

/// `handle_command_detailed` 的失败结果。
///
/// 除了原始错误文案，还记录失败是否已经由聊天区里的错误卡片呈现：卡片已经
/// 显示了原因与下一步时，调用方不能再追加一条 "Command Error:" 条目，否则同一
/// 个错误会在 `chat_history` 里出现两次。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandFailure {
    pub message: String,
    /// `true`：`fail_command` 已把错误卡片写入/更新到 `chat_history`。
    pub card_rendered: bool,
}

pub async fn handle_command(
    name: &str,
    args: Vec<String>,
    ctx: CommandContext<'_>,
) -> CommandResult {
    handle_command_detailed(name, args, ctx)
        .await
        .map_err(|failure| failure.message)
}

/// 执行斜杠命令，并在失败时告知错误是否已经落到错误卡片上。
pub async fn handle_command_detailed(
    name: &str,
    args: Vec<String>,
    ctx: CommandContext<'_>,
) -> Result<(), CommandFailure> {
    let mut card = crate::ui::components::command_feedback::begin_command(ctx.state, name, &args);
    let output_start = ctx.state.chat_history.len();
    let status_before = ctx.state.current_status_line.clone();
    let message_id_before = ctx.state.next_message_id;
    tokio::task::yield_now().await;

    let dispatch_args = args.clone();
    let result = dispatch_command(
        name,
        dispatch_args,
        CommandContext {
            state: &mut *ctx.state,
            agent_tx: ctx.agent_tx,
        },
    )
    .await;
    let message_id = (ctx.state.next_message_id > message_id_before).then(|| {
        ctx.state
            .active_message_id
            .filter(|id| *id >= message_id_before && *id < ctx.state.next_message_id)
            .unwrap_or(message_id_before)
    });

    match result {
        Ok(()) => {
            crate::ui::components::command_feedback::finish_command(
                ctx.state,
                &mut card,
                output_start,
                status_before,
                message_id,
            );
            Ok(())
        }
        Err(error) => {
            let card_rendered =
                crate::ui::components::command_feedback::fail_command(ctx.state, &card, &error);
            Err(CommandFailure {
                message: error,
                card_rendered,
            })
        }
    }
}

async fn dispatch_command(name: &str, args: Vec<String>, ctx: CommandContext<'_>) -> CommandResult {
    match name {
        "help" | "?" => core::help(ctx, args).await,
        "clear" | "new" | "reset" => core::clear(ctx, args).await,
        "exit" => core::exit(ctx, args).await,
        "about" => core::about(ctx, args).await,
        "status" => core::status(ctx, args).await,
        "chat" => chat::run(ctx, args).await,
        "share" => {
            let mut a = vec!["share".to_string()];
            a.extend(args);
            chat::run(ctx, a).await
        }
        "resume" => chat::resume_cmd(ctx, args).await,
        "restore" => utility::undo(ctx, args).await,
        // /mcp 无参数：打开 MCP 管理弹窗（/mcp 设置界面）
        "mcp" => {
            if args.is_empty() {
                ctx.state.open_mcp_modal();
                crate::ui::state::modal::load_mcp_server_rows(ctx.state).await;
                return Ok(());
            }
            mcp_wrapper(ctx, args).await
        }
        "memory" | "mem" | "mstore" => {
            let args = system::default_subcommand_args("memory", args);
            memory_wrapper(ctx, args).await
        }
        // /provider 无参数或 select 缺 id：打开提供商选择菜单（交互优先于报错）
        "provider" if args.is_empty() || (args[0] == "select" && args.len() < 2) => {
            ctx.state.close_palette();
            ctx.state.open_provider_menu();
            Ok(())
        }
        "provider" => provider_wrapper(ctx, args).await,
        "stats" => tools::stats(ctx, args).await,
        "cost" => compat::cost(ctx, args).await,
        "review" => compat::review(ctx, args).await,
        "pr-comments" | "pr_comments" => compat::pr_comments(ctx, args).await,
        "prs" => compat::prs(ctx, args).await,
        "bug" => compat::bug(ctx, args).await,
        "terminal-setup" => compat::terminal_setup(ctx, args).await,
        "mdm" => mdm_wrapper(ctx, args).await,
        "vim" => compat::vim(ctx, args).await,
        "mouse" => compat::mouse(ctx, args).await,
        "login" => compat::login(ctx, args).await,
        "logout" => compat::logout(ctx, args).await,
        // ── New compat commands ──────────────────────────────
        "code-review" => compat::code_review(ctx, args).await,
        "security-review" => compat::security_review(ctx, args).await,
        "simplify" => compat::simplify(ctx, args).await,
        "run" => compat::run(ctx, args).await,
        "verify" => compat::verify(ctx, args).await,
        "feedback" => compat::feedback(ctx, args).await,
        "tasks" => compat::tasks(ctx, args).await,
        "workflows" => compat::workflows(ctx, args).await,
        "context" => compat::context(ctx, args).await,
        "bashes" => compat::bashes(ctx, args).await,
        "lint" => compat::lint(ctx, args).await,
        "upgrade" => compat::upgrade(ctx, args).await,
        "ide" => compat::ide(ctx, args).await,
        // ── Aliases ─────────────────────────────────────────
        "version" => core::about(ctx, args).await,
        "config" => config::config(ctx, args).await,
        "compact" => utility::compact(ctx, args).await,
        "tokens" => compat::cost(ctx, args).await,
        "usage" => compat::cost(ctx, args).await,
        "remember" => {
            let mut a = vec!["add".to_string()];
            a.extend(args);
            memory_wrapper(ctx, a).await
        }
        "forget" => compat::forget(ctx, args).await,
        "todos" => compat::tasks(ctx, args).await,
        "tools" => tools::tools(ctx, args).await,
        // /model 无参数：打开交互式模型选择器（/model）。
        // 走 clap 的话 bare `/model` 会命中 "missing subcommand"，把一段 usage 报错
        // 塞进聊天记录 —— 而 /model 印出来的提示恰恰是「用 model picker」。
        // 单参数且不是 list/use 时按模型名处理，兑现同一句提示里的 `/model <name>`。
        "model" | "models" => match args.first().map(|s| s.as_str()) {
            None => {
                ctx.state.palette_history.clear();
                crate::ui::services::stream::refresh_models_on_entry(ctx.state, ctx.agent_tx).await;
                ctx.state
                    .open_palette(crate::ui::state::palette::PaletteMode::Model);
                ctx.state.selected_palette_index =
                    crate::ui::components::palette::model_selection_index(ctx.state);
                Ok(())
            }
            Some("list") | Some("use") | Some("help") | Some("--help") | Some("-h") => {
                model_wrapper(ctx, args).await
            }
            Some(_) => {
                let mut a = vec!["use".to_string()];
                a.extend(args);
                model_wrapper(ctx, a).await
            }
        },

        "settings" => config::config(ctx, args).await,
        "lang" => config::lang(ctx, args).await,
        "theme" => config::theme(ctx, args).await,
        "copy" => utility::copy(ctx, args).await,
        "undo" => utility::undo(ctx, args).await,
        // /init 的帮助、预览、离线参数及补充要求由 topic module 统一校验。
        "init" => init::run(ctx, args).await,
        "plan" => plan::run(ctx, args).await,
        // 保留原始参数：无参是维护提示词，不能在路由层注入 list。
        "loop" => loop_cmd::run(ctx, args).await,
        "goal-loop" => goal_loop_wrapper(ctx, args).await,
        "agents" => {
            let args = system::default_subcommand_args("agents", args);
            agents_wrapper(ctx, args).await
        }
        "hooks" => {
            let args = system::default_subcommand_args("hooks", args);
            hooks_wrapper(ctx, args).await
        }
        // /plugin 无参数：打开插件管理弹窗（/plugin）；
        // 带子命令（install/remove/...）仍走文本命令
        "plugin" => {
            if args.is_empty() {
                ctx.state.close_palette();
                ctx.state.open_plugins_modal(ctx.agent_tx).await;
                return Ok(());
            }
            plugin_wrapper(ctx, args).await
        }
        "skills" => {
            let args = system::default_subcommand_args("skills", args);
            skills_wrapper(ctx, args).await
        }
        "skill-doctor" => skill_doctor::run(ctx, args).await,
        // /extension 与 /extension market：打开市场弹窗（其余子命令保持文本输出）
        "extension" | "ext" => {
            if args.is_empty() || matches!(args[0].as_str(), "market" | "marketplace") {
                ctx.state.close_palette();
                ctx.state.open_market_modal().await;
                return Ok(());
            }
            extension_wrapper(ctx, args).await
        }
        "remote" => remote_wrapper(ctx, args).await,
        "permissions" => permissions::run(ctx, args).await,
        "fewer-permission-prompts" => fewer_permissions::run(ctx, args).await,
        "test" => test::run(ctx, args).await,
        "index" => index_ext_wrapper(ctx, args).await,
        "doctor" | "checkup" => doctor::run(ctx, args).await,
        "evolve" => evolve::run(ctx, args).await,
        "connect" => connect::run(ctx, args).await,
        "deep-link" => features::deep_link(ctx, args).await,
        "teleport" => features::teleport(ctx, args).await,
        // `teleport` 的声明别名。`alt_names` 只喂给 /help 与补全，输入 `/tp`
        // 仍然只有这里能接住 —— 漏一次就变成"看得见、用不了"。
        "tp" => features::teleport(ctx, args).await,
        "wiki" => features::wiki(ctx, args).await,
        "buddy" => features::buddy(ctx, args).await,
        "commit-and-push" => git_wrapper(args).await,
        "sandbox" => sandbox_wrapper(ctx, args).await,
        "feature-flags" => feature_flags_cmd(ctx, args).await,
        _ => {
            if let Some(result) = dispatch_extended_commands(
                name,
                &args,
                CommandContext {
                    state: &mut *ctx.state,
                    agent_tx: ctx.agent_tx,
                },
            )
            .await
            {
                return result;
            }
            if let Some(result) = dispatch_parity_commands(
                name,
                &args,
                CommandContext {
                    state: &mut *ctx.state,
                    agent_tx: ctx.agent_tx,
                },
            )
            .await
            {
                return result;
            }
            match name {
                n if system::is_declared_pending(n) => {
                    let content = format!(
                        "`/{}` is declared (aligned with Claude Code) but not implemented yet.",
                        n
                    );
                    ctx.state
                        .chat_history
                        .push(crate::types::ChatEntry::assistant(content).with_streaming(false));
                    Ok(())
                }
                _ => plugin_command_fallback(name, args, ctx).await,
            }
        }
    }
}

/// Git / config / session / debug / agent / workflow / utility 子命令。
///
/// 这些分支都是纯转发；拆出来后 `handle_command` 只保留需要交互特判的命令。
async fn dispatch_extended_commands(
    name: &str,
    args: &[String],
    ctx: CommandContext<'_>,
) -> Option<CommandResult> {
    match name {
        // ── Git subcommands ────────────────────────────────────
        "git" => Some(git_ext_wrapper(ctx, args.to_vec()).await),
        "git-status" => Some(extended::git_status(ctx, args.to_vec()).await),
        "git-log" => Some(extended::git_log(ctx, args.to_vec()).await),
        "git-diff" => Some(extended::git_diff(ctx, args.to_vec()).await),
        "git-branch" => Some(extended::git_branch(ctx, args.to_vec()).await),
        "git-merge" => Some(extended::git_merge(ctx, args.to_vec()).await),
        "git-rebase" => Some(extended::git_rebase(ctx, args.to_vec()).await),
        "git-stash" => Some(extended::git_stash(ctx, args.to_vec()).await),
        "git-tag" => Some(extended::git_tag(ctx, args.to_vec()).await),
        "git-blame" => Some(extended::git_blame(ctx, args.to_vec()).await),
        // ── Config subcommands ─────────────────────────────────
        "config-ext" => Some(config_ext_wrapper(ctx, args.to_vec()).await),
        "config-show" => Some(extended::config_show(ctx, args.to_vec()).await),
        "config-set" => Some(extended::config_set(ctx, args.to_vec()).await),
        "config-reset" => Some(extended::config_reset(ctx, args.to_vec()).await),
        "config-export" => Some(extended::config_export(ctx, args.to_vec()).await),
        "config-import" => Some(extended::config_import(ctx, args.to_vec()).await),
        // ── Session subcommands ────────────────────────────────
        "session" => Some(session_ext_wrapper(ctx, args.to_vec()).await),
        "session-list" => Some(extended::session_list(ctx, args.to_vec()).await),
        "session-resume" => Some(extended::session_resume(ctx, args.to_vec()).await),
        "session-delete" => Some(extended::session_delete(ctx, args.to_vec()).await),
        "session-export" => Some(extended::session_export(ctx, args.to_vec()).await),
        "session-title" => Some(extended::session_title(ctx, args.to_vec()).await),
        // ── Debug subcommands ──────────────────────────────────
        "debug" => Some(debug_ext_wrapper(ctx, args.to_vec()).await),
        "debug-log" => Some(extended::debug_log(ctx, args.to_vec()).await),
        "debug-tokens" => Some(extended::debug_tokens(ctx, args.to_vec()).await),
        "debug-tools" => Some(extended::debug_tools(ctx, args.to_vec()).await),
        "debug-state" => Some(extended::debug_state(ctx, args.to_vec()).await),
        "debug-perf" => Some(extended::debug_perf(ctx, args.to_vec()).await),
        // ── Agent subcommands ──────────────────────────────────
        "agent" => Some(agent_ext_wrapper(ctx, args.to_vec()).await),
        "agent-list" => Some(extended::agent_list(ctx, args.to_vec()).await),
        "agent-switch" => Some(extended::agent_switch(ctx, args.to_vec()).await),
        "agent-create" => Some(extended::agent_create(ctx, args.to_vec()).await),
        "agent-delete" => Some(extended::agent_delete(ctx, args.to_vec()).await),
        // ── Workflow subcommands ───────────────────────────────
        "workflow" => Some(workflow_ext_wrapper(ctx, args.to_vec()).await),
        "workflow-list" => Some(extended::workflow_list(ctx, args.to_vec()).await),
        "workflow-run" => Some(extended::workflow_run(ctx, args.to_vec()).await),
        "workflow-create" => Some(extended::workflow_create(ctx, args.to_vec()).await),
        "workflow-edit" => Some(extended::workflow_edit(ctx, args.to_vec()).await),
        // ── Utility commands ───────────────────────────────────
        "paste" => Some(extended::paste_cmd(ctx, args.to_vec()).await),
        "clear-screen" => Some(extended::clear_screen(ctx, args.to_vec()).await),
        "compact-ext" => Some(extended::compact_cmd(ctx, args.to_vec()).await),
        "cost-breakdown" => Some(extended::cost_cmd(ctx, args.to_vec()).await),
        "model-info" => Some(extended::model_cmd(ctx, args.to_vec()).await),
        "provider-info" => Some(extended::provider_cmd(ctx, args.to_vec()).await),
        "temperature" => Some(extended::temperature_cmd(ctx, args.to_vec()).await),
        "token-count" => Some(extended::tokens_cmd(ctx, args.to_vec()).await),
        "undo-edit" => Some(extended::undo_cmd(ctx, args.to_vec()).await),
        "redo-edit" => Some(extended::redo_cmd(ctx, args.to_vec()).await),
        "pending-diff" => Some(extended::diff_cmd(ctx, args.to_vec()).await),
        "code-review-ext" => Some(extended::review_cmd(ctx, args.to_vec()).await),
        "run-tests" => Some(extended::test_cmd(ctx, args.to_vec()).await),
        "run-lint" => Some(extended::lint_cmd(ctx, args.to_vec()).await),
        "run-format" => Some(extended::format_cmd(ctx, args.to_vec()).await),
        "gen-docs" => Some(extended::docs_cmd(ctx, args.to_vec()).await),
        "explain-code" => Some(extended::explain_cmd(ctx, args.to_vec()).await),
        "suggest-refactor" => Some(extended::refactor_cmd(ctx, args.to_vec()).await),
        "suggest-optimize" => Some(extended::optimize_cmd(ctx, args.to_vec()).await),
        // ── Proactive & Remote Settings ─────────────────────────
        "suggestions" => Some(extended::suggestions_cmd(ctx, args.to_vec()).await),
        "remote-settings" => Some(extended::remote_settings_cmd(ctx, args.to_vec()).await),
        "voice" => Some(extended::voice_cmd(ctx, args.to_vec()).await),
        "notifications" => Some(extended::notifications_cmd(ctx, args.to_vec()).await),
        _ => None,
    }
}

/// Conversation / parity 命令与别名。
async fn dispatch_parity_commands(
    name: &str,
    args: &[String],
    ctx: CommandContext<'_>,
) -> Option<CommandResult> {
    match name {
        // ── Conversation (parity) ───────────────────
        "export" => Some(extended::export_conversation(ctx, args.to_vec()).await),
        "import" => Some(import::run(ctx, args.to_vec()).await),
        "diff" => Some(extended::diff_top(ctx, args.to_vec()).await),
        "files" => Some(extended::files_in_context(ctx, args.to_vec()).await),
        "rewind" | "checkpoint" => Some(extended::rewind(ctx, args.to_vec()).await),
        "rename" => Some(extended::rename_session(ctx, args.to_vec()).await),
        // ── parity: newly implemented commands ──────
        "add-dir" => Some(extended::add_dir(ctx, args.to_vec()).await),
        "cd" => Some(extended::cd(ctx, args.to_vec()).await),
        "branch" => Some(extended::branch_conversation(ctx, args.to_vec()).await),
        "list-agents" => Some(extended::list_agents(ctx, args.to_vec()).await),
        "subtask" => Some(extended::subtask(ctx, args.to_vec()).await),
        "subagent" | "sa" => Some(extended::subagent_lifecycle(ctx, args.to_vec()).await),
        "reload-skills" => Some(skills::reload(ctx, args.to_vec()).await),
        "team-onboarding" => Some(team_onboarding::run(ctx, args.to_vec()).await),
        "autocompact" => Some(parity::autocompact(ctx, args.to_vec()).await),
        "effort" => Some(extended::effort(ctx, args.to_vec()).await),
        "fast" => Some(extended::fast(ctx, args.to_vec()).await),
        "fork" => Some(extended::fork(ctx, args.to_vec()).await),
        "summary" => Some(extended::summary_cmd(ctx, args.to_vec()).await),
        "recap" | "away" | "catchup" => Some(extended::recap(ctx, args.to_vec()).await),
        // ── parity.rs 里补齐的实现 ─────────────────────
        "env" => Some(parity::env(ctx, args.to_vec()).await),
        "lens" => Some(parity::lens(ctx, args.to_vec()).await),
        "release-notes" => Some(parity::release_notes(ctx, args.to_vec()).await),
        "history" => Some(parity::history(ctx, args.to_vec()).await),
        "mode" => Some(parity::mode(ctx, args.to_vec()).await),
        "output-style" => Some(parity::output_style(ctx, args.to_vec()).await),
        "tag" => Some(parity::tag(ctx, args.to_vec()).await),
        "keybindings" => Some(parity::keybindings(ctx, args.to_vec()).await),
        "reload-plugins" => Some(parity::reload_plugins(ctx, args.to_vec()).await),
        "statusline" => Some(parity::statusline(ctx, args.to_vec()).await),
        "poor" => Some(parity::poor(ctx, args.to_vec()).await),
        "attach" => Some(parity::attach(ctx, args.to_vec()).await),
        "tui" => Some(parity::tui(ctx, args.to_vec()).await),
        "network" => Some(parity::network(ctx, args.to_vec()).await),
        "proactive" => Some(parity::proactive(ctx, args.to_vec()).await),
        "advisor" => Some(parity::advisor(ctx, args.to_vec()).await),
        "autonomy" => Some(parity::autonomy(ctx, args.to_vec()).await),
        "coordinator" => Some(parity::coordinator(ctx, args.to_vec()).await),
        "goal" => Some(parity::goal(ctx, args.to_vec()).await),
        "insights" => Some(parity::insights(ctx, args.to_vec()).await),
        "heapdump" => Some(parity::heapdump(ctx, args.to_vec()).await),
        "debug-tool-call" => Some(parity::debug_tool_call(ctx, args.to_vec()).await),
        "torch" => Some(parity::torch(ctx, args).await),
        "perf-issue" => Some(parity::perf_issue(ctx, args).await),
        "onboarding" => Some(parity::onboarding(ctx, args).await),
        "init-verifiers" => Some(parity::init_verifiers(ctx, args).await),
        "assistant" => Some(parity::assistant(ctx, args).await),
        "agents-platform" => Some(parity::agents_platform(ctx, args).await),
        "artifacts" => Some(parity::artifacts(ctx, args).await),
        "stickers" => Some(parity::stickers(ctx, args).await),
        "install-github-app" => Some(parity::install_github_app(ctx, args.to_vec()).await),
        "install-slack-app" => Some(parity::install_slack_app(ctx, args.to_vec()).await),
        "subscribe-pr" => Some(parity::subscribe_pr(ctx, args.to_vec()).await),
        "issue" => Some(parity::issue(ctx, args.to_vec()).await),
        "job" => Some(parity::job(ctx, args.to_vec()).await),
        "monitor" => Some(parity::monitor(ctx, args.to_vec()).await),
        "daemon" => Some(parity::daemon(ctx, args.to_vec()).await),
        "peers" => Some(parity::peers(ctx, args.to_vec()).await),
        "send" => Some(parity::send(ctx, args.to_vec()).await),
        "claim-main" => Some(parity::claim_main(ctx, args.to_vec()).await),
        "bridge-kick" => Some(parity::bridge_kick(ctx, args.to_vec()).await),
        "remote-control" => Some(parity::remote_control(ctx, args.to_vec()).await),
        "mobile" => Some(parity::mobile(ctx, args.to_vec()).await),
        "desktop" => Some(parity::desktop(ctx, args.to_vec()).await),
        "chrome" => Some(parity::chrome(ctx, args).await),
        "web-tools" => Some(parity::web_tools(ctx, args).await),
        "web-setup" => Some(parity::web_setup(ctx, args).await),
        "privacy-settings" => Some(parity::privacy_settings(ctx, args).await),
        "extra-usage" => Some(parity::extra_usage(ctx, args).await),
        "rate-limit-options" => Some(parity::rate_limit_options(ctx, args).await),
        "passes" => Some(parity::passes(ctx, args).await),
        "skill-search" => Some(parity::skill_search(ctx, args.to_vec()).await),
        "skill-learning" => Some(parity::skill_learning(ctx, args).await),
        "skill-store" => Some(parity::skill_store(ctx, args).await),
        "memory-stores" => Some(parity::memory_stores(ctx, args.to_vec()).await),
        "local-memory" => Some(parity::local_memory(ctx, args.to_vec()).await),
        "local-vault" => Some(parity::local_vault(ctx, args.to_vec()).await),
        "vault" => Some(parity::vault(ctx, args.to_vec()).await),
        "ultraplan" => Some(parity::ultraplan(ctx, args).await),
        "ultrareview" => Some(parity::ultrareview(ctx, args).await),
        "brief" => Some(parity::brief(ctx, args).await),
        "btw" => Some(parity::btw(ctx, args).await),
        "think-back" => Some(parity::think_back(ctx, args).await),
        "weekly-report" => Some(parity::weekly_report(ctx, args).await),
        // ── 别名 / 补齐命令（command gaps）─────────────
        "continue" => Some(chat::continue_cmd(ctx, args.to_vec()).await),
        "quit" => Some(core::exit(ctx, args.to_vec()).await),
        "hist" => Some(parity::history(ctx, args.to_vec()).await),
        "allowed-tools" => Some(permissions::run(ctx, args.to_vec()).await),
        "watch-pr" => Some(parity::subscribe_pr(ctx, args.to_vec()).await),
        "api" => Some(provider_wrapper(ctx, args.to_vec()).await),
        "app" => Some(parity::desktop(ctx, args.to_vec()).await),
        "ios" => Some(parity::mobile(ctx, args.to_vec()).await),
        "android" => Some(parity::mobile(ctx, args.to_vec()).await),
        "who" => Some(parity::peers(ctx, args.to_vec()).await),
        "cron" => Some(parity::schedule(ctx, args.to_vec()).await),
        "rc" => Some(parity::remote_control(ctx, args.to_vec()).await),
        "rcs" => Some(parity::remote_control(ctx, args.to_vec()).await),
        "agent-mail" => Some(parity::agent_mail(ctx, args.to_vec()).await),
        "color" => Some(config::theme(ctx, args.to_vec()).await),
        "detach" => Some(parity::detach(ctx, args.to_vec()).await),
        "schedule" => Some(parity::schedule(ctx, args.to_vec()).await),
        "triggers" => Some(parity::triggers(ctx, args.to_vec()).await),
        "commit" => Some(git_wrapper(args.to_vec()).await),
        "commit-push-pr" => Some(parity::commit_push_pr(ctx, args.to_vec()).await),
        "remote-env" => Some(parity::remote_env(ctx, args.to_vec()).await),
        "pipes" => Some(parity::pipes(ctx, args.to_vec()).await),
        "pipe-status" => Some(parity::pipe_status(ctx, args.to_vec()).await),
        "break-cache" => Some(parity::break_cache(ctx, args.to_vec()).await),
        "autofix-pr" => Some(parity::autofix_pr(ctx, args.to_vec()).await),
        "thinkback-play" => Some(parity::thinkback_play(ctx, args.to_vec()).await),
        "force-snip" => Some(parity::force_snip(ctx, args.to_vec()).await),
        "remote-control-server" => Some(parity::remote_control_server(ctx, args.to_vec()).await),
        _ => None,
    }
}
simple_command_wrapper!(
    model_wrapper,
    "model",
    crate::commands::model::ModelCommand,
    crate::commands::model::execute_model_command
);

simple_command_wrapper!(
    provider_wrapper,
    "provider",
    crate::commands::provider::ProviderCommand,
    crate::commands::provider::execute_provider_command
);

simple_command_wrapper!(
    memory_wrapper,
    "memory",
    crate::commands::memory::MemoryCommand,
    crate::commands::memory::execute_memory_command
);

async fn mcp_wrapper(ctx: CommandContext<'_>, args: Vec<String>) -> CommandResult {
    let cmd = clap::Command::new("mcp");
    let cmd = crate::commands::mcp::McpCommand::augment_subcommands(cmd);

    let cli_args = std::iter::once("mcp".to_string()).chain(args);

    match cmd.try_get_matches_from(cli_args) {
        Ok(matches) => {
            let mcp_cmd = crate::commands::mcp::McpCommand::from_arg_matches(&matches)
                .map_err(|e| e.to_string())?;

            let needs_refresh = matches!(
                &mcp_cmd,
                crate::commands::mcp::McpCommand::Add { .. }
                    | crate::commands::mcp::McpCommand::Remove { .. }
                    | crate::commands::mcp::McpCommand::Import { .. }
                    | crate::commands::mcp::McpCommand::Refresh
                    | crate::commands::mcp::McpCommand::Install { .. }
            );

            let msg = crate::commands::mcp::execute_mcp_command(mcp_cmd)
                .await
                .map_err(|e| e.to_string())?;

            if needs_refresh {
                let _ = ctx
                    .agent_tx
                    .send(crate::runtime::messages::AgentRequest::McpRefresh)
                    .await;
            }

            ctx.state.chat_history.push(crate::types::ChatEntry {
                is_streaming: Some(false),
                ..crate::types::ChatEntry::assistant(msg)
            });
            Ok(())
        }
        Err(e) => {
            ctx.state.chat_history.push(crate::types::ChatEntry {
                is_streaming: Some(false),
                ..crate::types::ChatEntry::assistant(e.render().to_string())
            });
            Ok(())
        }
    }
}

simple_command_wrapper!(
    skills_wrapper,
    "skills",
    crate::commands::skills::SkillsCommand,
    crate::commands::skills::execute_skills_command
);

simple_command_wrapper!(
    goal_loop_wrapper,
    "goal-loop",
    crate::commands::goal_loop::GoalLoopCommand,
    crate::commands::goal_loop::execute_goal_loop_command
);

simple_command_wrapper!(
    agents_wrapper,
    "agents",
    crate::commands::agents::AgentsCommand,
    crate::commands::agents::execute_agents_command
);

simple_command_wrapper!(
    hooks_wrapper,
    "hooks",
    crate::commands::hooks::HooksCommand,
    crate::commands::hooks::execute_hooks_command
);

simple_command_wrapper!(
    plugin_wrapper,
    "plugin",
    crate::commands::plugin::PluginCommand,
    crate::commands::plugin::execute_plugin_command
);

async fn extension_wrapper(ctx: CommandContext<'_>, args: Vec<String>) -> CommandResult {
    let args_str: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    match crate::commands::extension::execute_extension_command(&args_str).await {
        Ok(msg) => {
            ctx.state.chat_history.push(crate::types::ChatEntry {
                is_streaming: Some(false),
                ..crate::types::ChatEntry::assistant(msg)
            });
            Ok(())
        }
        Err(e) => {
            ctx.state.chat_history.push(crate::types::ChatEntry {
                is_streaming: Some(false),
                ..crate::types::ChatEntry::assistant(e.to_string())
            });
            Ok(())
        }
    }
}

simple_command_wrapper!(
    remote_wrapper,
    "remote",
    crate::commands::remote::RemoteCommand,
    crate::commands::remote::execute_remote_command
);

/// 把 `/commit-and-push` 后面的参数解析成 `GitCommand`。
///
/// clap 要求 argv[0] 是程序名、argv[1] 是子命令名，而子命令本身就叫
/// `commit-and-push`，所以前缀必须出现两次（旧代码用两次 `chain` 表达同一件事，
/// 解析实现收在 `commands::git` 里，见 `parse_commit_and_push_args`）。
async fn git_wrapper(args: Vec<String>) -> CommandResult {
    let git_cmd = crate::commands::git::parse_commit_and_push_args(args)?;
    crate::commands::git::execute_git_command(git_cmd)
        .await
        .map_err(|e| e.to_string())
}

async fn git_ext_wrapper(ctx: CommandContext<'_>, args: Vec<String>) -> CommandResult {
    let sub = args
        .first()
        .cloned()
        .unwrap_or_else(|| "status".to_string());
    let rest: Vec<String> = args.into_iter().skip(1).collect();
    match sub.as_str() {
        "status" => extended::git_status(ctx, rest).await,
        "log" => extended::git_log(ctx, rest).await,
        "diff" => extended::git_diff(ctx, rest).await,
        "branch" => extended::git_branch(ctx, rest).await,
        "merge" => extended::git_merge(ctx, rest).await,
        "rebase" => extended::git_rebase(ctx, rest).await,
        "stash" => extended::git_stash(ctx, rest).await,
        "tag" => extended::git_tag(ctx, rest).await,
        "blame" => extended::git_blame(ctx, rest).await,
        _ => {
            push_msg_to_ctx(ctx, format!("Unknown git subcommand: {}. Use: status, log, diff, branch, merge, rebase, stash, tag, blame", sub));
            Ok(())
        }
    }
}

async fn config_ext_wrapper(ctx: CommandContext<'_>, args: Vec<String>) -> CommandResult {
    let sub = args.first().cloned().unwrap_or_else(|| "show".to_string());
    let rest: Vec<String> = args.into_iter().skip(1).collect();
    match sub.as_str() {
        "show" => extended::config_show(ctx, rest).await,
        "set" => extended::config_set(ctx, rest).await,
        "reset" => extended::config_reset(ctx, rest).await,
        "export" => extended::config_export(ctx, rest).await,
        "import" => extended::config_import(ctx, rest).await,
        _ => {
            push_msg_to_ctx(
                ctx,
                format!(
                    "Unknown config subcommand: {}. Use: show, set, reset, export, import",
                    sub
                ),
            );
            Ok(())
        }
    }
}

async fn session_ext_wrapper(ctx: CommandContext<'_>, args: Vec<String>) -> CommandResult {
    let sub = args.first().cloned().unwrap_or_else(|| "list".to_string());
    let rest: Vec<String> = args.into_iter().skip(1).collect();
    match sub.as_str() {
        "list" => extended::session_list(ctx, rest).await,
        "resume" => extended::session_resume(ctx, rest).await,
        "delete" => extended::session_delete(ctx, rest).await,
        "export" => extended::session_export(ctx, rest).await,
        "title" => extended::session_title(ctx, rest).await,
        _ => {
            push_msg_to_ctx(
                ctx,
                format!(
                    "Unknown session subcommand: {}. Use: list, resume, delete, export, title",
                    sub
                ),
            );
            Ok(())
        }
    }
}

async fn debug_ext_wrapper(ctx: CommandContext<'_>, args: Vec<String>) -> CommandResult {
    let sub = args.first().cloned().unwrap_or_else(|| "state".to_string());
    let rest: Vec<String> = args.into_iter().skip(1).collect();
    match sub.as_str() {
        "log" => extended::debug_log(ctx, rest).await,
        "tokens" => extended::debug_tokens(ctx, rest).await,
        "tools" => extended::debug_tools(ctx, rest).await,
        "state" => extended::debug_state(ctx, rest).await,
        "perf" => extended::debug_perf(ctx, rest).await,
        _ => {
            push_msg_to_ctx(
                ctx,
                format!(
                    "Unknown debug subcommand: {}. Use: log, tokens, tools, state, perf",
                    sub
                ),
            );
            Ok(())
        }
    }
}

async fn agent_ext_wrapper(ctx: CommandContext<'_>, args: Vec<String>) -> CommandResult {
    let sub = args.first().cloned().unwrap_or_else(|| "list".to_string());
    let rest: Vec<String> = args.into_iter().skip(1).collect();
    match sub.as_str() {
        "list" => extended::agent_list(ctx, rest).await,
        "switch" => extended::agent_switch(ctx, rest).await,
        "create" => extended::agent_create(ctx, rest).await,
        "delete" => extended::agent_delete(ctx, rest).await,
        _ => {
            push_msg_to_ctx(
                ctx,
                format!(
                    "Unknown agent subcommand: {}. Use: list, switch, create, delete",
                    sub
                ),
            );
            Ok(())
        }
    }
}

async fn workflow_ext_wrapper(ctx: CommandContext<'_>, args: Vec<String>) -> CommandResult {
    let sub = args.first().cloned().unwrap_or_else(|| "list".to_string());
    let rest: Vec<String> = args.into_iter().skip(1).collect();
    match sub.as_str() {
        "list" => extended::workflow_list(ctx, rest).await,
        "run" => extended::workflow_run(ctx, rest).await,
        "create" => extended::workflow_create(ctx, rest).await,
        "edit" => extended::workflow_edit(ctx, rest).await,
        _ => {
            push_msg_to_ctx(
                ctx,
                format!(
                    "Unknown workflow subcommand: {}. Use: list, run, create, edit",
                    sub
                ),
            );
            Ok(())
        }
    }
}

async fn index_ext_wrapper(ctx: CommandContext<'_>, args: Vec<String>) -> CommandResult {
    let sub = args
        .first()
        .cloned()
        .unwrap_or_else(|| "status".to_string());
    let rest: Vec<String> = args.into_iter().skip(1).collect();
    match sub.as_str() {
        "status" => extended::index_status(ctx, rest).await,
        "rebuild" => extended::index_rebuild(ctx, rest).await,
        "structure" => index_cmd(ctx, rest).await,
        _ => {
            push_msg_to_ctx(
                ctx,
                format!(
                    "Unknown index subcommand: {}. Use: status, rebuild, structure",
                    sub
                ),
            );
            Ok(())
        }
    }
}

fn push_msg_to_ctx(ctx: CommandContext<'_>, content: impl Into<String>) {
    ctx.state
        .chat_history
        .push(crate::types::ChatEntry::assistant(content).with_streaming(false));
}

/// Sandbox command wrapper
async fn sandbox_wrapper(ctx: CommandContext<'_>, args: Vec<String>) -> CommandResult {
    let sub_cmd = args.first().map(|s| s.as_str()).unwrap_or("status");

    let message = match sub_cmd {
        "on" | "enable" => {
            let Some(session) = ctx.state.sandbox_session.clone() else {
                push_msg_to_ctx(ctx, crate::core::i18n::t1("sandbox.not_initialized"));
                return Ok(());
            };
            match tokio::task::spawn_blocking(move || session.set_enabled(true)).await {
                Ok(Ok(())) => {
                    ctx.state.sandbox_enabled = true;
                    crate::core::i18n::t1("sandbox.enabled")
                }
                Ok(Err(error)) => error.to_string(),
                Err(error) => error.to_string(),
            }
        }
        "off" | "disable" => {
            if let Some(session) = &ctx.state.sandbox_session {
                session
                    .set_enabled(false)
                    .map_err(|error| error.to_string())?;
            }
            ctx.state.sandbox_enabled = false;
            crate::core::i18n::t1("sandbox.disabled")
        }
        "help" | "install" => crate::core::i18n::t1("sandbox.help"),
        _ => {
            if ctx
                .state
                .sandbox_session
                .as_ref()
                .is_some_and(|session| session.enabled())
            {
                crate::core::i18n::t1("sandbox.enabled")
            } else {
                crate::core::i18n::t1("sandbox.disabled")
            }
        }
    };

    ctx.state.chat_history.push(crate::types::ChatEntry {
        is_streaming: Some(false),
        ..crate::types::ChatEntry::assistant(message)
    });

    Ok(())
}

#[cfg(test)]
mod sandbox_command_tests {
    use super::*;

    #[tokio::test]
    async fn enable_without_runtime_does_not_claim_success() {
        let mut state = crate::ui::state::ChatState::test_fixture();
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        sandbox_wrapper(
            CommandContext {
                state: &mut state,
                agent_tx: &tx,
            },
            vec!["on".into()],
        )
        .await
        .expect("command");
        assert!(!state.sandbox_enabled);
        assert_eq!(
            state.chat_history.last().expect("report").content,
            crate::core::i18n::t1("sandbox.not_initialized")
        );
    }

    #[tokio::test]
    async fn disable_updates_the_execution_handle() {
        let mut state = crate::ui::state::ChatState::test_fixture();
        let session = crate::core::sandbox::session::SessionSandbox::default();
        session.require_enabled();
        state.sandbox_session = Some(session.clone());
        state.sandbox_enabled = true;
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        sandbox_wrapper(
            CommandContext {
                state: &mut state,
                agent_tx: &tx,
            },
            vec!["off".into()],
        )
        .await
        .expect("command");
        assert!(!session.enabled());
        assert!(!state.sandbox_enabled);
    }
}

/// `git_wrapper` 解析失败时返回 clap 渲染的错误，而不是 panic 或执行 git。
#[tokio::test]
async fn git_wrapper_rejects_unknown_flags_before_running_git() {
    let err = git_wrapper(vec!["--definitely-not-a-flag".to_string()])
        .await
        .expect_err("unknown flag must fail to parse");
    assert!(
        err.contains("unexpected argument") || err.contains("--definitely-not-a-flag"),
        "unexpected clap error: {err}"
    );
}

/// 参数采用 JSON 数组传给回合内技能分派，不再次按空白或 shell 规则拆分。
fn encode_user_skill_request(name: &str, args: &[String]) -> Result<String, serde_json::Error> {
    Ok(format!("/{} {}", name, serde_json::to_string(args)?))
}

/// 仅转交可信的用户调用请求；正文展开、Plan 和权限规则仍由 agent 执行路径负责。
async fn dispatch_user_skill(
    skill: &crate::agent::skills::loader::SkillDefinition,
    args: &[String],
    ctx: CommandContext<'_>,
) -> CommandResult {
    if !skill.metadata.user_may_invoke() {
        return Err(
            crate::core::i18n::t1("cmd.skills.not_user_invocable").replace("{name}", &skill.name)
        );
    }
    let text = encode_user_skill_request(&skill.name, args).map_err(|error| error.to_string())?;
    let message_id = ctx.state.next_message_id;
    ctx.agent_tx
        .send(crate::runtime::messages::AgentRequest::SendUserInput {
            message_id,
            input: crate::types::UserInput::command_eligible(text),
        })
        .await
        .map_err(|_| crate::core::i18n::t1("cmd.skills.send_failed"))?;
    ctx.state.next_message_id += 1;
    Ok(())
}

async fn plugin_command_fallback(
    name: &str,
    args: Vec<String>,
    ctx: CommandContext<'_>,
) -> CommandResult {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    // 同名目录技能优先于插件 shell，即便用户不可调用也不能落到插件执行。
    if let Some(skill) = crate::agent::skills::catalog::discover_skills(&cwd)
        .await
        .into_iter()
        .find(|skill| skill.name == name)
    {
        return dispatch_user_skill(&skill, &args, ctx).await;
    }
    let result = crate::core::plugins::execute_plugin_command(&cwd, name, &args).await?;

    let Some(result) = result else {
        // 未知命令：用已有的 fuzzy 评分给出 "did you mean" 建议
        let mut suggestion = String::new();
        let query = name.to_lowercase();
        let mut best: Option<(i32, &str)> = None;
        for cmd in system::ALL_COMMANDS {
            if let Some(score) = system::fuzzy_score(cmd, &query) {
                let better = best.as_ref().map(|(s, _)| score > *s).unwrap_or(true);
                if better && score >= 300 {
                    best = Some((score, cmd.name));
                }
            }
        }
        if let Some((_, cmd_name)) = best {
            suggestion = format!(" — did you mean /{}?", cmd_name);
        }
        return Err(format!("Unknown command: /{}{}", name, suggestion));
    };

    let mut lines = vec![format!(
        "Plugin command `/{}` from `{}` ({}) {}",
        result.command_name,
        result.source,
        result.plugin_name,
        if result.success {
            "completed."
        } else {
            "failed."
        }
    )];

    if !args.is_empty() {
        lines.push(format!("args: {}", args.join(" ")));
    }
    if !result.stdout.is_empty() {
        lines.push(format!("stdout:\n{}", result.stdout));
    }
    if !result.stderr.is_empty() {
        lines.push(format!("stderr:\n{}", result.stderr));
    }
    if !result.success {
        if result.timed_out {
            lines.push("status: timed out".to_string());
        } else {
            lines.push(format!("exit_code: {:?}", result.exit_code));
        }
    }

    ctx.state.chat_history.push(crate::types::ChatEntry {
        is_streaming: Some(false),
        ..crate::types::ChatEntry::assistant(lines.join("\n"))
    });

    Ok(())
}

/// /index command - manually trigger code structure indexing
async fn index_cmd(ctx: CommandContext<'_>, args: Vec<String>) -> CommandResult {
    use crate::core::context::structure_index::StructureIndex;
    use std::path::Path;

    let start = std::time::Instant::now();

    // Get the directory to index (default: current directory)
    let dir = if args.is_empty() {
        std::env::current_dir().map_err(|e| e.to_string())?
    } else {
        Path::new(&args[0]).to_path_buf()
    };

    if !dir.exists() {
        ctx.state.chat_history.push(crate::types::ChatEntry {
            is_streaming: Some(false),
            ..crate::types::ChatEntry::assistant(format!("Directory not found: {}", dir.display()))
        });
        return Ok(());
    }

    let mut index = StructureIndex::new();
    let mut file_count = 0;
    let mut error_count = 0;

    // 走 `utils::file_walk` 的统一口径 —— 和 `ContextEngine` 的索引一致。
    // 以前是 `WalkDir` + 一串**绝对路径**子串判断：`path_str.contains("/.")`
    // 只要仓库的任一祖先目录以 `.` 开头（`~/.local/src/foo` 之类），整棵树
    // 一条都进不来；`target/`、`node_modules` 同理会误伤同名的源码目录。
    for entry in crate::utils::file_walk::walk(&dir, &crate::utils::file_walk::WalkOptions::new())
        .flatten()
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
    {
        let path = entry.path();
        let path_str = path.to_string_lossy().to_string();

        // 扩展名白名单走单一事实源（以前这里自己写了一份六个扩展名的表，
        // 与语义索引的口径不一致）。
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if !crate::core::tools::codebase_search::is_indexable_ext(ext) {
            continue;
        }

        // Read and index the file
        match std::fs::read_to_string(path) {
            Ok(content) => {
                index.index_file(&path_str, &content);
                file_count += 1;
            }
            Err(e) => {
                error_count += 1;
                log::warn!("Failed to read {}: {}", path_str, e);
            }
        }
    }

    let elapsed = start.elapsed();

    // Build summary
    let mut summary = Vec::new();
    summary.push("Code Structure Index Complete".to_string());
    summary.push(String::new());
    summary.push(format!("Directory: {}", dir.display()));
    summary.push(format!("Files indexed: {}", file_count));
    summary.push(format!("⏱ Time: {:.2}s", elapsed.as_secs_f64()));

    if error_count > 0 {
        summary.push(format!(" Errors: {}", error_count));
    }

    summary.push(String::new());
    summary.push("Index Statistics:".to_string());
    summary.push(format!("   Functions: {}", index.functions.len()));
    summary.push(format!("   Types: {}", index.types.len()));
    summary.push(format!("   Imports: {}", index.imports.len()));
    summary.push(format!("   Call graph entries: {}", index.call_graph.len()));

    // Store the index in the state for later use
    ctx.state.structure_index = Some(index);

    ctx.state.chat_history.push(crate::types::ChatEntry {
        is_streaming: Some(false),
        ..crate::types::ChatEntry::assistant(summary.join("\n"))
    });

    Ok(())
}

/// Feature flags command - list or toggle feature flags
async fn feature_flags_cmd(ctx: CommandContext<'_>, args: Vec<String>) -> CommandResult {
    if args.is_empty() {
        // List all feature flags
        let flags = ctx.state.feature_flags.list_flags();
        let mut output = String::from("Feature Flags:\n\n");

        for (name, enabled) in flags {
            output.push_str(&format!(
                "   {}: {}\n",
                name,
                if enabled { "enabled" } else { "disabled" }
            ));
        }

        output.push_str("\nUsage: /feature-flags <flag_name> [on|off]\n");
        output.push_str("Example: /feature-flags vim_mode off\n");

        ctx.state.chat_history.push(crate::types::ChatEntry {
            is_streaming: Some(false),
            ..crate::types::ChatEntry::assistant(output)
        });
    } else if args.len() == 1 {
        // Show specific flag details
        let flag_name = &args[0];
        if let Some(flag) = ctx.state.feature_flags.get_flag(flag_name) {
            let output = format!(
                "Feature Flag: {}\n\nDescription: {}\nStatus: {}\nRollout: {}%\nAllowed users: {}\nDenied users: {}",
                flag.name,
                flag.description,
                if flag.enabled { "enabled" } else { "disabled" },
                flag.rollout_percentage,
                if flag.allowed_users.is_empty() { "none".to_string() } else { flag.allowed_users.join(", ") },
                if flag.denied_users.is_empty() { "none".to_string() } else { flag.denied_users.join(", ") }
            );

            ctx.state.chat_history.push(crate::types::ChatEntry {
                is_streaming: Some(false),
                ..crate::types::ChatEntry::assistant(output)
            });
        } else {
            ctx.state.chat_history.push(crate::types::ChatEntry {
                is_streaming: Some(false),
                ..crate::types::ChatEntry::assistant(format!("Unknown feature flag: {}", flag_name))
            });
        }
    } else if args.len() == 2 {
        // Toggle flag
        let flag_name = &args[0];
        let state = &args[1];

        if ctx.state.feature_flags.get_flag(flag_name).is_none() {
            ctx.state.chat_history.push(crate::types::ChatEntry {
                is_streaming: Some(false),
                ..crate::types::ChatEntry::assistant(format!("Unknown feature flag: {}", flag_name))
            });
            return Ok(());
        }

        match state.to_lowercase().as_str() {
            "on" | "enable" | "true" | "1" => {
                ctx.state.feature_flags.set_enabled(flag_name, true);
                ctx.state.chat_history.push(crate::types::ChatEntry {
                    is_streaming: Some(false),
                    ..crate::types::ChatEntry::assistant(format!(
                        "Feature flag '{}' enabled",
                        flag_name
                    ))
                });
            }
            "off" | "disable" | "false" | "0" => {
                ctx.state.feature_flags.set_enabled(flag_name, false);
                ctx.state.chat_history.push(crate::types::ChatEntry {
                    is_streaming: Some(false),
                    ..crate::types::ChatEntry::assistant(format!(
                        "Feature flag '{}' disabled",
                        flag_name
                    ))
                });
            }
            _ => {
                ctx.state.chat_history.push(crate::types::ChatEntry {
                    is_streaming: Some(false),
                    ..crate::types::ChatEntry::assistant(format!(
                        "Invalid state '{}'. Use: on/off, enable/disable, true/false",
                        state
                    ))
                });
            }
        }
    } else {
        ctx.state.chat_history.push(crate::types::ChatEntry {
            is_streaming: Some(false),
            ..crate::types::ChatEntry::assistant(
                "Usage: /feature-flags [flag_name] [on|off]".to_string(),
            )
        });
    }

    Ok(())
}

/// MDM command wrapper
async fn mdm_wrapper(ctx: CommandContext<'_>, args: Vec<String>) -> CommandResult {
    let sub_cmd = args.first().map(|s| s.as_str()).unwrap_or("status");

    let message = match sub_cmd {
        "enroll" => {
            if let Some(server_url) = args.get(1) {
                match ctx.state.mdm.enroll(server_url) {
                    Ok(()) => format!("Enrolled in MDM server: {}", server_url),
                    Err(e) => format!("Failed to enroll: {}", e),
                }
            } else {
                "Usage: /mdm enroll <server_url>".to_string()
            }
        }
        "unenroll" => {
            ctx.state.mdm.unenroll();
            "Unenrolled from MDM server".to_string()
        }
        "sync" => match ctx.state.mdm.sync_policies().await {
            Ok(()) => {
                let status = ctx.state.mdm.get_status();
                format!("Policies synced\n\n{}", status)
            }
            Err(e) => format!("Failed to sync policies: {}", e),
        },
        _ => {
            let status = ctx.state.mdm.get_status();
            format!("MDM Status\n\n{}", status)
        }
    };

    ctx.state.chat_history.push(crate::types::ChatEntry {
        is_streaming: Some(false),
        ..crate::types::ChatEntry::assistant(message)
    });

    Ok(())
}

#[cfg(test)]
mod dispatch_tests {
    use super::*;
    use crate::runtime::messages::AgentRequest;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn feature_flag_listing_preserves_state_labels_and_spacing() {
        let mut state = crate::ui::state::ChatState::test_fixture();
        state.feature_flags.set_enabled("vim_mode", true);
        state.feature_flags.set_enabled("voice_mode", false);
        let mut expected_rows: Vec<String> = state
            .feature_flags
            .list_flags()
            .into_iter()
            .map(|(name, enabled)| {
                format!(
                    "   {name}: {}",
                    if enabled { "enabled" } else { "disabled" }
                )
            })
            .collect();
        expected_rows.sort();
        let (tx, mut rx) = mpsc::channel(1);
        feature_flags_cmd(
            CommandContext {
                state: &mut state,
                agent_tx: &tx,
            },
            vec![],
        )
        .await
        .expect("listing flags should succeed");
        let entry = state
            .chat_history
            .last()
            .expect("listing should be displayed");
        let (body, usage) = entry.content.split_once("\nUsage:").expect("usage suffix");
        let mut actual_rows: Vec<_> = body
            .strip_prefix("Feature Flags:\n\n")
            .expect("listing header")
            .lines()
            .map(str::to_owned)
            .collect();
        actual_rows.sort();
        assert_eq!(actual_rows, expected_rows);
        assert_eq!(
            usage,
            " /feature-flags <flag_name> [on|off]\nExample: /feature-flags vim_mode off\n"
        );
        assert_eq!(entry.is_streaming, Some(false));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn bare_model_commands_refresh_even_when_models_are_cached() {
        for command in ["model", "models"] {
            let mut state = crate::ui::state::ChatState::test_fixture();
            state.available_models = vec!["cached-model".into()];
            state.current_model = "cached-model".into();
            let (agent_tx, mut agent_rx) = mpsc::channel(2);
            handle_command(
                command,
                Vec::new(),
                CommandContext {
                    state: &mut state,
                    agent_tx: &agent_tx,
                },
            )
            .await
            .unwrap();
            assert!(state.is_palette_open());
            assert_eq!(state.palette_mode, crate::ui::state::PaletteMode::Model);
            assert!(state.models_loading());
            assert_eq!(state.available_models, ["cached-model"]);
            assert!(matches!(
                agent_rx.try_recv(),
                Ok(AgentRequest::ListModels { force: true })
            ));
            assert!(agent_rx.try_recv().is_err());
        }
    }

    fn directory_skill(user_invocable: bool) -> crate::agent::skills::loader::SkillDefinition {
        crate::agent::skills::loader::SkillDefinition {
            name: "fixture-directory-id".into(),
            description: "Fixture skill".into(),
            location: "fixture/SKILL.md".into(),
            body: "SECRET BODY: must not be expanded by slash routing".into(),
            disabled: false,
            version: None,
            metadata: crate::agent::skills::loader::SkillMetadata {
                name: "Display name, not the invocation ID".into(),
                user_invocable,
                ..Default::default()
            },
        }
    }

    #[test]
    fn user_skill_encoding_preserves_upstream_argument_boundaries() {
        let args =
            system::split_command_args(r#"--path "a  b" '' "" C:\work\file.rs don't 'two words'"#);
        assert_eq!(
            args,
            [
                "--path",
                "a  b",
                "",
                "",
                r"C:\work\file.rs",
                "don't",
                "two words"
            ]
        );
        let encoded = encode_user_skill_request("fixture-directory-id", &args).unwrap();
        let (name, payload) = encoded.split_once(' ').unwrap();
        assert_eq!(name, "/fixture-directory-id");
        assert_eq!(serde_json::from_str::<Vec<String>>(payload).unwrap(), args);
        assert_eq!(
            encode_user_skill_request("fixture", &[]).unwrap(),
            "/fixture []"
        );
        let escaped = vec!["\"quoted\" 'single' \\ $()\n中文".to_string()];
        let encoded = encode_user_skill_request("fixture", &escaped).unwrap();
        assert_eq!(
            serde_json::from_str::<Vec<String>>(encoded.split_once(' ').unwrap().1).unwrap(),
            escaped
        );
    }

    #[tokio::test]
    async fn user_skill_dispatch_sends_only_command_eligible_id_and_json_args() {
        let mut state = crate::ui::state::ChatState::test_fixture();
        state.approval_mode = crate::types::ApprovalMode::Plan;
        let message_id = state.next_message_id;
        let (agent_tx, mut agent_rx) = mpsc::channel(1);
        let args = vec!["a  b".to_string(), String::new(), "quote'\\\"".to_string()];
        dispatch_user_skill(
            &directory_skill(true),
            &args,
            CommandContext {
                state: &mut state,
                agent_tx: &agent_tx,
            },
        )
        .await
        .unwrap();
        match agent_rx.try_recv().unwrap() {
            AgentRequest::SendUserInput {
                message_id: id,
                input,
            } => {
                assert_eq!(id, message_id);
                assert_eq!(input.intent, crate::types::InputIntent::CommandEligible);
                assert!(input.images.is_empty());
                let (name, payload) = input.text.split_once(' ').unwrap();
                assert_eq!(name, "/fixture-directory-id");
                assert_eq!(serde_json::from_str::<Vec<String>>(payload).unwrap(), args);
                assert!(!input.text.contains("SECRET BODY"));
            }
            other => panic!("expected SendUserInput, got {other:?}"),
        }
        assert_eq!(state.next_message_id, message_id + 1);
        assert_eq!(state.approval_mode, crate::types::ApprovalMode::Plan);
    }

    #[tokio::test]
    async fn non_user_invocable_skill_is_rejected_without_sending_a_request() {
        let mut state = crate::ui::state::ChatState::test_fixture();
        let message_id = state.next_message_id;
        let (agent_tx, mut agent_rx) = mpsc::channel(1);
        let error = dispatch_user_skill(
            &directory_skill(false),
            &[],
            CommandContext {
                state: &mut state,
                agent_tx: &agent_tx,
            },
        )
        .await
        .unwrap_err();
        assert!(error.contains("fixture-directory-id"));
        assert!(agent_rx.try_recv().is_err());
        assert_eq!(state.next_message_id, message_id);
    }

    #[tokio::test]
    async fn closed_agent_channel_does_not_consume_a_skill_message_id() {
        let mut state = crate::ui::state::ChatState::test_fixture();
        let message_id = state.next_message_id;
        let (agent_tx, agent_rx) = mpsc::channel(1);
        drop(agent_rx);
        assert!(dispatch_user_skill(
            &directory_skill(true),
            &[],
            CommandContext {
                state: &mut state,
                agent_tx: &agent_tx
            },
        )
        .await
        .is_err());
        assert_eq!(state.next_message_id, message_id);
    }

    #[tokio::test]
    async fn compact_forwards_focus_instructions_to_the_agent() {
        let mut state = crate::ui::state::ChatState::new();
        let (agent_tx, mut agent_rx) = mpsc::channel(4);

        handle_command(
            "compact",
            vec![
                "focus".to_string(),
                "on".to_string(),
                "the".to_string(),
                "API".to_string(),
            ],
            CommandContext {
                state: &mut state,
                agent_tx: &agent_tx,
            },
        )
        .await
        .unwrap();

        match agent_rx.try_recv().expect("compress request") {
            AgentRequest::Compress {
                instructions,
                message_id,
            } => {
                assert_eq!(instructions.as_deref(), Some("focus on the API"));
                assert!(message_id > 0);
            }
            other => panic!("expected Compress, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn bare_memory_shows_the_current_memory_instead_of_clap_usage() {
        let mut state = crate::ui::state::ChatState::new();
        let (agent_tx, _agent_rx) = mpsc::channel(1);

        handle_command(
            "memory",
            Vec::new(),
            CommandContext {
                state: &mut state,
                agent_tx: &agent_tx,
            },
        )
        .await
        .unwrap();

        let reply = &state.chat_history.last().expect("memory output").content;
        assert!(reply.contains("memory"), "got: {reply}");
        assert!(!reply.contains("Usage:"), "clap error leaked: {reply}");
    }

    #[tokio::test]
    async fn quit_is_wired_to_the_same_handler_as_exit() {
        let mut state = crate::ui::state::ChatState::new();
        let (agent_tx, _agent_rx) = mpsc::channel(1);

        handle_command(
            "quit",
            Vec::new(),
            CommandContext {
                state: &mut state,
                agent_tx: &agent_tx,
            },
        )
        .await
        .unwrap();

        assert!(state.should_exit);
    }

    #[tokio::test]
    async fn unknown_config_subcommands_explain_the_syntax_without_touching_settings() {
        let mut state = crate::ui::state::ChatState::new();
        let (agent_tx, _agent_rx) = mpsc::channel(1);

        handle_command(
            "config",
            vec!["definitely-not-a-subcommand".to_string()],
            CommandContext {
                state: &mut state,
                agent_tx: &agent_tx,
            },
        )
        .await
        .unwrap();

        let reply = &state.chat_history.last().expect("config response").content;
        assert!(reply.contains("Unknown config subcommand"));
        assert!(reply.contains("/config set"));
    }

    /// `handle_command` 及其子分派器的函数体源码。
    ///
    /// 为什么要读源码：`ALL_COMMANDS` 里的命令一旦漏了 `match` 分支，行为是
    /// **静默**的 —— `is_declared_pending()` 只认 `category == "Pending"`，
    /// 其余孤儿会照常出现在 `/help` 和补全里，敲下去才报 Unknown command。
    /// `/eval` 就这样活了很久。这条规则没法用"调一遍"来测（`/commit`、
    /// `/login` 之类真的会跑 git、开浏览器），所以退一步守住"声明必须有分支"
    /// 这个可静态判定的部分。
    fn dispatch_bodies() -> Vec<&'static str> {
        const SOURCE: &str = include_str!("mod.rs");
        [
            "async fn dispatch_command(",
            "async fn dispatch_extended_commands(",
            "async fn dispatch_parity_commands(",
        ]
        .into_iter()
        .filter_map(|header| {
            let start = SOURCE.find(header)?;
            let rest = &SOURCE[start..];
            let end = rest.find("\n}\n")?;
            Some(&rest[..end])
        })
        .collect()
    }

    /// 从 `match` 分支里抠出所有字符串字面量（命令名没有转义字符）。
    fn dispatched_names() -> Vec<&'static str> {
        let mut names = Vec::new();
        for body in dispatch_bodies() {
            let mut rest = body;
            while let Some(open) = rest.find('"') {
                let after = &rest[open + 1..];
                let Some(close) = after.find('"') else {
                    break;
                };
                names.push(&after[..close]);
                rest = &after[close + 1..];
            }
        }
        names
    }

    #[test]
    fn every_declared_command_reaches_a_dispatch_arm() {
        let names = dispatched_names();
        let mut missing = Vec::new();
        for cmd in crate::commands::system::ALL_COMMANDS {
            for name in std::iter::once(cmd.name).chain(cmd.alt_names.iter().copied()) {
                if !names.contains(&name) {
                    missing.push(format!("{} (declared as `{}`)", name, cmd.name));
                }
            }
        }
        assert!(
            missing.is_empty(),
            "declared but never dispatched — these would answer Unknown command:\n  {}",
            missing.join("\n  ")
        );
    }

    /// 悬空声明只是"用不了"，写错命令名则连线索都没有 —— 这里确认
    /// typo 会指向真正的命令（`/perm` → `/permissions`）。
    #[tokio::test]
    async fn unknown_commands_suggest_the_closest_declared_name() {
        let mut state = crate::ui::state::ChatState::test_fixture();
        let (agent_tx, _agent_rx) = mpsc::channel(1);

        let err = handle_command(
            "perm",
            Vec::new(),
            CommandContext {
                state: &mut state,
                agent_tx: &agent_tx,
            },
        )
        .await
        .unwrap_err();

        assert!(err.contains("Unknown command: /perm"), "{err}");
        assert!(err.contains("did you mean /permissions?"), "{err}");
    }

    #[tokio::test]
    async fn consecutive_commands_keep_prior_output_and_structured_result_cards() {
        crate::core::i18n::reset_for_tests();
        let mut state = crate::ui::state::ChatState::new();
        let (agent_tx, _agent_rx) = mpsc::channel(1);

        for command in ["config", "model"] {
            handle_command(
                "help",
                vec![command.to_string()],
                CommandContext {
                    state: &mut state,
                    agent_tx: &agent_tx,
                },
            )
            .await
            .unwrap();
        }

        let cards = state
            .chat_history
            .iter()
            .filter(|entry| crate::ui::components::command_feedback::is_command_card(entry))
            .collect::<Vec<_>>();
        assert_eq!(cards.len(), 2);
        for card in cards {
            assert_eq!(card.status, Some(crate::types::EntryStatus::Success));
            assert!(card.content.contains("### /help"));
            assert!(card
                .content
                .contains(&crate::core::i18n::t1("ui.command.card.status.completed")));
            assert!(card
                .content
                .contains(&crate::core::i18n::t1("ui.command.next.help")));
        }
        let rendered = state
            .chat_history
            .iter()
            .map(|entry| entry.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("# /config"));
        assert!(rendered.contains("# /model"));
    }

    #[tokio::test]
    async fn compact_command_shows_progress_and_updates_the_same_card_with_details() {
        crate::core::i18n::reset_for_tests();
        let mut state = crate::ui::state::ChatState::new();
        let (agent_tx, mut agent_rx) = mpsc::channel(2);

        handle_command(
            "compact",
            Vec::new(),
            CommandContext {
                state: &mut state,
                agent_tx: &agent_tx,
            },
        )
        .await
        .unwrap();

        let message_id = match agent_rx.try_recv().expect("compress request") {
            AgentRequest::Compress { message_id, .. } => message_id,
            other => panic!("expected Compress, got {other:?}"),
        };
        let progress = state
            .chat_history
            .iter()
            .find(|entry| entry.content.contains("### /compact"))
            .expect("compact progress card");
        assert_eq!(progress.status, Some(crate::types::EntryStatus::InProgress));
        assert!(progress
            .content
            .contains(&crate::core::i18n::t1("ui.compaction.working")));
        assert!(progress
            .content
            .contains(&crate::core::i18n::t1("ui.command.compact.working_detail")));

        crate::ui::services::stream::handle_stream_update(
            &mut state,
            crate::runtime::messages::StreamMessage::Trace {
                message_id,
                event: "auto_compact".into(),
                payload: serde_json::json!({
                    "on": true,
                    "tokens_before": 114839,
                    "tokens_after": 5765,
                    "strategy": "force_au2_summary"
                }),
            },
            &agent_tx,
        )
        .await
        .unwrap();
        let after_trace = state
            .chat_history
            .iter()
            .find(|entry| entry.content.contains("### /compact"))
            .expect("compact card after trace");
        assert!(after_trace.content.contains("114,839"));
        assert!(after_trace.content.contains("5,765"));
        assert!(after_trace.content.contains("force_au2_summary"));
        assert_eq!(
            state.token_usage.as_ref().map(|usage| usage.prompt_tokens),
            Some(5765)
        );

        crate::ui::services::stream::handle_stream_update(
            &mut state,
            crate::runtime::messages::StreamMessage::Content {
                message_id,
                content: "Context compressed: tokens 114839 -> 5765, message count 10.".into(),
            },
            &agent_tx,
        )
        .await
        .unwrap();
        let result = state
            .chat_history
            .iter()
            .find(|entry| entry.content.contains("### /compact"))
            .expect("compact result card");
        assert_eq!(result.status, Some(crate::types::EntryStatus::Success));
        assert!(result.content.contains("10"));
        assert!(result.content.contains("Messages kept") || result.content.contains("保留消息"));
        assert!(
            result
                .content
                .contains("Stored in the active session context")
                || result.content.contains("摘要已写入")
        );
        assert!(result.content.contains("Ctrl+O"));
        assert!(result.content.contains("/summary"));
        assert!(state.chat_history.iter().all(|entry| {
            !entry.content.starts_with("Context compressed: tokens")
                && !entry.content.starts_with("Context compacted:")
        }));

        crate::ui::services::stream::handle_stream_update(
            &mut state,
            crate::runtime::messages::StreamMessage::Done { message_id },
            &agent_tx,
        )
        .await
        .unwrap();
        let settled = state
            .chat_history
            .iter()
            .find(|entry| entry.content.contains("### /compact"))
            .expect("settled compact card");
        assert_eq!(settled.status, Some(crate::types::EntryStatus::Success));
        assert_ne!(state.current_status_line.as_deref(), Some("Done"));
    }

    #[tokio::test]
    async fn compact_done_without_content_keeps_trace_numbers() {
        crate::core::i18n::reset_for_tests();
        let mut state = crate::ui::state::ChatState::new();
        let (agent_tx, mut agent_rx) = mpsc::channel(2);

        handle_command(
            "compact",
            Vec::new(),
            CommandContext {
                state: &mut state,
                agent_tx: &agent_tx,
            },
        )
        .await
        .unwrap();
        let message_id = match agent_rx.try_recv().expect("compress request") {
            AgentRequest::Compress { message_id, .. } => message_id,
            other => panic!("expected Compress, got {other:?}"),
        };

        crate::ui::services::stream::handle_stream_update(
            &mut state,
            crate::runtime::messages::StreamMessage::Trace {
                message_id,
                event: "auto_compact".into(),
                payload: serde_json::json!({
                    "on": true,
                    "tokens_before": 9000,
                    "tokens_after": 1200,
                    "strategy": "summary"
                }),
            },
            &agent_tx,
        )
        .await
        .unwrap();
        crate::ui::services::stream::handle_stream_update(
            &mut state,
            crate::runtime::messages::StreamMessage::Done { message_id },
            &agent_tx,
        )
        .await
        .unwrap();

        let card = state
            .chat_history
            .iter()
            .find(|entry| entry.content.contains("### /compact"))
            .expect("compact card");
        assert_eq!(card.status, Some(crate::types::EntryStatus::Success));
        assert!(card.content.contains("9,000"));
        assert!(card.content.contains("1,200"));
        assert!(card.content.contains("summary"));
    }

    #[tokio::test]
    async fn failed_command_card_contains_reason_and_next_step_once() {
        crate::core::i18n::reset_for_tests();
        let mut state = crate::ui::state::ChatState::new();
        let (agent_tx, _agent_rx) = mpsc::channel(1);
        let failure = handle_command_detailed(
            "perm",
            Vec::new(),
            CommandContext {
                state: &mut state,
                agent_tx: &agent_tx,
            },
        )
        .await
        .unwrap_err();
        assert!(
            failure.card_rendered,
            "失败必须由错误卡片呈现：{}",
            failure.message
        );

        let cards = state
            .chat_history
            .iter()
            .filter(|entry| crate::ui::components::command_feedback::is_command_card(entry))
            .collect::<Vec<_>>();
        assert_eq!(cards.len(), 1, "失败后只有一张错误卡片");
        let card = cards[0];
        assert_eq!(card.status, Some(crate::types::EntryStatus::Error));
        assert!(card.content.contains("### /perm"));
        assert!(card.content.contains("Unknown command: /perm"));
        assert!(
            card.content.contains("Check the command name") || card.content.contains("检查命令名")
        );
        assert!(
            state
                .chat_history
                .iter()
                .all(|entry| !entry.content.starts_with("Command Error:")),
            "chat_history 中不能再出现重复的 Command Error 条目"
        );
    }

    #[tokio::test]
    async fn clear_on_empty_session_does_not_treat_its_own_card_as_history() {
        crate::core::i18n::reset_for_tests();
        let mut state = crate::ui::state::ChatState::new();
        state.chat_history.clear();
        let (agent_tx, _agent_rx) = mpsc::channel(1);

        handle_command(
            "clear",
            Vec::new(),
            CommandContext {
                state: &mut state,
                agent_tx: &agent_tx,
            },
        )
        .await
        .unwrap();

        assert!(!state.show_clear_confirmation);
        let card = state.chat_history.last().expect("clear result card");
        assert_eq!(card.status, Some(crate::types::EntryStatus::Success));
        assert!(card
            .content
            .contains(&crate::core::i18n::t1("ui.clear.result.nothing")));
    }

    /// 失败只落一张错误卡片：`conversation_entry_count` 不把卡片算进对话条目，
    /// 也不会出现一条重复的 "Command Error:" 条目。
    #[tokio::test]
    async fn failed_command_renders_only_one_error_card_and_is_not_counted_as_conversation() {
        crate::core::i18n::reset_for_tests();
        let mut state = crate::ui::state::ChatState::test_fixture();
        state.chat_history.clear();
        let (agent_tx, _agent_rx) = mpsc::channel(1);

        let failure = handle_command_detailed(
            "perm",
            Vec::new(),
            CommandContext {
                state: &mut state,
                agent_tx: &agent_tx,
            },
        )
        .await
        .expect_err("unknown command must fail");
        assert!(failure.card_rendered, "{}", failure.message);
        assert!(failure.message.contains("Unknown command: /perm"));

        assert_eq!(state.chat_history.len(), 1, "{:?}", state.chat_history);
        assert_eq!(
            state.chat_history[0].status,
            Some(crate::types::EntryStatus::Error)
        );
        assert_eq!(
            crate::ui::components::command_feedback::conversation_entry_count(&state),
            0
        );
    }

    /// 成功命令不受影响：只更新自己的卡片，不出现 Command Error 条目。
    #[tokio::test]
    async fn successful_command_leaves_single_success_card_without_error_entry() {
        crate::core::i18n::reset_for_tests();
        let mut state = crate::ui::state::ChatState::test_fixture();
        state.chat_history.clear();
        let (agent_tx, _agent_rx) = mpsc::channel(1);

        handle_command(
            "about",
            Vec::new(),
            CommandContext {
                state: &mut state,
                agent_tx: &agent_tx,
            },
        )
        .await
        .unwrap();

        let cards = state
            .chat_history
            .iter()
            .filter(|entry| crate::ui::components::command_feedback::is_command_card(entry))
            .collect::<Vec<_>>();
        assert_eq!(cards.len(), 1, "{:?}", state.chat_history);
        assert_eq!(cards[0].status, Some(crate::types::EntryStatus::Success));
        assert!(state
            .chat_history
            .iter()
            .all(|entry| !entry.content.starts_with("Command Error:")));
    }

    #[tokio::test]
    async fn usage_error_in_async_command_settles_the_card_instead_of_queueing() {
        crate::core::i18n::reset_for_tests();
        let mut state = crate::ui::state::ChatState::new();
        let (agent_tx, mut agent_rx) = mpsc::channel(2);
        let before_id = state.next_message_id;

        handle_command(
            "git-branch",
            vec!["create".to_string()],
            CommandContext {
                state: &mut state,
                agent_tx: &agent_tx,
            },
        )
        .await
        .unwrap();

        assert!(
            agent_rx.try_recv().is_err(),
            "a usage error must not send an agent request"
        );
        assert_eq!(state.next_message_id, before_id);
        let card = state
            .chat_history
            .iter()
            .rev()
            .find(|entry| crate::ui::components::command_feedback::is_command_card(entry))
            .expect("command card");
        assert_eq!(card.status, Some(crate::types::EntryStatus::Success));
        assert!(card
            .content
            .contains(&crate::core::i18n::t1("ui.command.card.status.completed")));
        assert!(
            state
                .chat_history
                .iter()
                .any(|entry| entry.content.contains("Usage: /git branch create")),
            "the usage output stays visible below the card"
        );
    }
}
