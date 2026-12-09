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

pub async fn handle_command(
    name: &str,
    args: Vec<String>,
    ctx: CommandContext<'_>,
) -> CommandResult {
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
        // /mcp 无参数：打开 MCP 管理弹窗（对标 Claude Code 的 /mcp 设置界面）
        "mcp" => {
            if args.is_empty() {
                ctx.state.open_mcp_modal();
                crate::ui::state::modal::load_mcp_server_rows(ctx.state).await;
                return Ok(());
            }
            mcp_wrapper(ctx, args).await
        }
        "memory" => {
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
        // /model 无参数：打开交互式模型选择器（对标 Claude Code /model）。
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
        // /plugin 无参数：打开插件管理弹窗（对标 Claude Code /plugin）；
        // 带子命令（install/remove/...）仍走文本命令
        "plugin" => {
            if args.is_empty() {
                ctx.state.close_palette();
                ctx.state.open_plugins_modal(&ctx.agent_tx).await;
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
        // ── Git subcommands ────────────────────────────────────
        "git" => git_ext_wrapper(ctx, args).await,
        "git-status" => extended::git_status(ctx, args).await,
        "git-log" => extended::git_log(ctx, args).await,
        "git-diff" => extended::git_diff(ctx, args).await,
        "git-branch" => extended::git_branch(ctx, args).await,
        "git-merge" => extended::git_merge(ctx, args).await,
        "git-rebase" => extended::git_rebase(ctx, args).await,
        "git-stash" => extended::git_stash(ctx, args).await,
        "git-tag" => extended::git_tag(ctx, args).await,
        "git-blame" => extended::git_blame(ctx, args).await,
        // ── Config subcommands ─────────────────────────────────
        "config-ext" => config_ext_wrapper(ctx, args).await,
        "config-show" => extended::config_show(ctx, args).await,
        "config-set" => extended::config_set(ctx, args).await,
        "config-reset" => extended::config_reset(ctx, args).await,
        "config-export" => extended::config_export(ctx, args).await,
        "config-import" => extended::config_import(ctx, args).await,
        // ── Session subcommands ────────────────────────────────
        "session" => session_ext_wrapper(ctx, args).await,
        "session-list" => extended::session_list(ctx, args).await,
        "session-resume" => extended::session_resume(ctx, args).await,
        "session-delete" => extended::session_delete(ctx, args).await,
        "session-export" => extended::session_export(ctx, args).await,
        "session-title" => extended::session_title(ctx, args).await,
        // ── Debug subcommands ──────────────────────────────────
        "debug" => debug_ext_wrapper(ctx, args).await,
        "debug-log" => extended::debug_log(ctx, args).await,
        "debug-tokens" => extended::debug_tokens(ctx, args).await,
        "debug-tools" => extended::debug_tools(ctx, args).await,
        "debug-state" => extended::debug_state(ctx, args).await,
        "debug-perf" => extended::debug_perf(ctx, args).await,
        // ── Agent subcommands ──────────────────────────────────
        "agent" => agent_ext_wrapper(ctx, args).await,
        "agent-list" => extended::agent_list(ctx, args).await,
        "agent-switch" => extended::agent_switch(ctx, args).await,
        "agent-create" => extended::agent_create(ctx, args).await,
        "agent-delete" => extended::agent_delete(ctx, args).await,
        // ── Workflow subcommands ───────────────────────────────
        "workflow" => workflow_ext_wrapper(ctx, args).await,
        "workflow-list" => extended::workflow_list(ctx, args).await,
        "workflow-run" => extended::workflow_run(ctx, args).await,
        "workflow-create" => extended::workflow_create(ctx, args).await,
        "workflow-edit" => extended::workflow_edit(ctx, args).await,
        // ── Utility commands ───────────────────────────────────
        "paste" => extended::paste_cmd(ctx, args).await,
        "clear-screen" => extended::clear_screen(ctx, args).await,
        "compact-ext" => extended::compact_cmd(ctx, args).await,
        "cost-breakdown" => extended::cost_cmd(ctx, args).await,
        "model-info" => extended::model_cmd(ctx, args).await,
        "provider-info" => extended::provider_cmd(ctx, args).await,
        "temperature" => extended::temperature_cmd(ctx, args).await,
        "token-count" => extended::tokens_cmd(ctx, args).await,
        "undo-edit" => extended::undo_cmd(ctx, args).await,
        "redo-edit" => extended::redo_cmd(ctx, args).await,
        "pending-diff" => extended::diff_cmd(ctx, args).await,
        "code-review-ext" => extended::review_cmd(ctx, args).await,
        "run-tests" => extended::test_cmd(ctx, args).await,
        "run-lint" => extended::lint_cmd(ctx, args).await,
        "run-format" => extended::format_cmd(ctx, args).await,
        "gen-docs" => extended::docs_cmd(ctx, args).await,
        "explain-code" => extended::explain_cmd(ctx, args).await,
        "suggest-refactor" => extended::refactor_cmd(ctx, args).await,
        "suggest-optimize" => extended::optimize_cmd(ctx, args).await,
        // ── Proactive & Remote Settings ─────────────────────────
        "suggestions" => extended::suggestions_cmd(ctx, args).await,
        "remote-settings" => extended::remote_settings_cmd(ctx, args).await,
        "voice" => extended::voice_cmd(ctx, args).await,
        "notifications" => extended::notifications_cmd(ctx, args).await,
        // ── Conversation (Claude Code parity) ───────────────────
        "export" => extended::export_conversation(ctx, args).await,
        "import" => import::run(ctx, args).await,
        "diff" => extended::diff_top(ctx, args).await,
        "files" => extended::files_in_context(ctx, args).await,
        "rewind" | "checkpoint" => extended::rewind(ctx, args).await,
        "rename" => extended::rename_session(ctx, args).await,
        // ── Claude Code parity: newly implemented commands ──────
        "add-dir" => extended::add_dir(ctx, args).await,
        "cd" => extended::cd(ctx, args).await,
        "branch" => extended::branch_conversation(ctx, args).await,
        "list-agents" => extended::list_agents(ctx, args).await,
        "subtask" => extended::subtask(ctx, args).await,
        "reload-skills" => skills::reload(ctx, args).await,
        "team-onboarding" => team_onboarding::run(ctx, args).await,
        "autocompact" => parity::autocompact(ctx, args).await,
        "effort" => extended::effort(ctx, args).await,
        "fast" => extended::fast(ctx, args).await,
        "fork" => extended::fork(ctx, args).await,
        "summary" => extended::summary_cmd(ctx, args).await,
        "recap" | "away" | "catchup" => extended::recap(ctx, args).await,
        // ── 对标 Claude Code：parity.rs 里补齐的实现 ─────────────────────
        "env" => parity::env(ctx, args).await,
        "lens" => parity::lens(ctx, args).await,
        "release-notes" => parity::release_notes(ctx, args).await,
        "history" => parity::history(ctx, args).await,
        "mode" => parity::mode(ctx, args).await,
        "output-style" => parity::output_style(ctx, args).await,
        "tag" => parity::tag(ctx, args).await,
        "keybindings" => parity::keybindings(ctx, args).await,
        "reload-plugins" => parity::reload_plugins(ctx, args).await,
        "statusline" => parity::statusline(ctx, args).await,
        "poor" => parity::poor(ctx, args).await,
        "attach" => parity::attach(ctx, args).await,
        "tui" => parity::tui(ctx, args).await,
        "network" => parity::network(ctx, args).await,
        "proactive" => parity::proactive(ctx, args).await,
        "advisor" => parity::advisor(ctx, args).await,
        "autonomy" => parity::autonomy(ctx, args).await,
        "coordinator" => parity::coordinator(ctx, args).await,
        // current/view/clear 与持久列表扩展由 goal topic 严格区分。
        "goal" => parity::goal(ctx, args).await,
        "insights" => parity::insights(ctx, args).await,
        "heapdump" => parity::heapdump(ctx, args).await,
        "debug-tool-call" => parity::debug_tool_call(ctx, args).await,
        "torch" => parity::torch(ctx, &args).await,
        "perf-issue" => parity::perf_issue(ctx, &args).await,
        "onboarding" => parity::onboarding(ctx, &args).await,
        "init-verifiers" => parity::init_verifiers(ctx, &args).await,
        "assistant" => parity::assistant(ctx, &args).await,
        "agents-platform" => parity::agents_platform(ctx, &args).await,
        "artifacts" => parity::artifacts(ctx, &args).await,
        "stickers" => parity::stickers(ctx, &args).await,
        "install-github-app" => parity::install_github_app(ctx, args).await,
        "install-slack-app" => parity::install_slack_app(ctx, args).await,
        "subscribe-pr" => parity::subscribe_pr(ctx, args).await,
        "issue" => parity::issue(ctx, args).await,
        "job" => parity::job(ctx, args).await,
        "monitor" => parity::monitor(ctx, args).await,
        "daemon" => parity::daemon(ctx, args).await,
        "peers" => parity::peers(ctx, args).await,
        "send" => parity::send(ctx, args).await,
        "claim-main" => parity::claim_main(ctx, args).await,
        "bridge-kick" => parity::bridge_kick(ctx, args).await,
        "remote-control" => parity::remote_control(ctx, args).await,
        "mobile" => parity::mobile(ctx, args).await,
        "desktop" => parity::desktop(ctx, args).await,
        "chrome" => parity::chrome(ctx, &args).await,
        "web-tools" => parity::web_tools(ctx, &args).await,
        "web-setup" => parity::web_setup(ctx, &args).await,
        "privacy-settings" => parity::privacy_settings(ctx, &args).await,
        "extra-usage" => parity::extra_usage(ctx, &args).await,
        "rate-limit-options" => parity::rate_limit_options(ctx, &args).await,
        "passes" => parity::passes(ctx, &args).await,
        "skill-search" => parity::skill_search(ctx, args).await,
        "skill-learning" => parity::skill_learning(ctx, &args).await,
        "skill-store" => parity::skill_store(ctx, &args).await,
        "memory-stores" => parity::memory_stores(ctx, args).await,
        "local-memory" => parity::local_memory(ctx, args).await,
        "local-vault" => parity::local_vault(ctx, args).await,
        "vault" => parity::vault(ctx, args).await,
        "ultraplan" => parity::ultraplan(ctx, &args).await,
        "ultrareview" => parity::ultrareview(ctx, &args).await,
        "brief" => parity::brief(ctx, &args).await,
        "btw" => parity::btw(ctx, &args).await,
        "think-back" => parity::think_back(ctx, &args).await,
        "weekly-report" => parity::weekly_report(ctx, &args).await,
        // ── 对标 Claude Code 的别名 / 补齐命令（command gaps）─────────────
        "continue" => chat::continue_cmd(ctx, args).await,
        "quit" => core::exit(ctx, args).await,
        "hist" => parity::history(ctx, args).await,
        "mem" | "mstore" => {
            let args = system::default_subcommand_args("memory", args);
            memory_wrapper(ctx, args).await
        }
        "allowed-tools" => permissions::run(ctx, args).await,
        "watch-pr" => parity::subscribe_pr(ctx, args).await,
        "api" => provider_wrapper(ctx, args).await,
        "app" => parity::desktop(ctx, args).await,
        "ios" => parity::mobile(ctx, args).await,
        "android" => parity::mobile(ctx, args).await,
        "who" => parity::peers(ctx, args).await,
        "cron" => parity::schedule(ctx, args).await,
        "rc" => parity::remote_control(ctx, args).await,
        "rcs" => parity::remote_control(ctx, args).await,
        "agent-mail" => parity::agent_mail(ctx, args).await,
        "color" => config::theme(ctx, args).await,
        "detach" => parity::detach(ctx, args).await,
        "schedule" => parity::schedule(ctx, args).await,
        "triggers" => parity::triggers(ctx, args).await,
        "commit" => git_wrapper(args).await,
        "commit-push-pr" => parity::commit_push_pr(ctx, args).await,
        "remote-env" => parity::remote_env(ctx, args).await,
        "pipes" => parity::pipes(ctx, args).await,
        "pipe-status" => parity::pipe_status(ctx, args).await,
        "break-cache" => parity::break_cache(ctx, args).await,
        "autofix-pr" => parity::autofix_pr(ctx, args).await,
        "thinkback-play" => parity::thinkback_play(ctx, args).await,
        "force-snip" => parity::force_snip(ctx, args).await,
        "remote-control-server" => parity::remote_control_server(ctx, args).await,
        // ── 对标 Claude Code：已声明待实现的命令 ─────────────────
        // 仅占位提示，尚未实现；逐个补齐实现后在此添加真实分支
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

    let cli_args = std::iter::once("mcp".to_string()).chain(args.into_iter());

    match cmd.try_get_matches_from(cli_args) {
        Ok(matches) => {
            let mcp_cmd = crate::commands::mcp::McpCommand::from_arg_matches(&matches)
                .map_err(|e| e.to_string())?;

            let needs_refresh = match &mcp_cmd {
                crate::commands::mcp::McpCommand::Add { .. }
                | crate::commands::mcp::McpCommand::Remove { .. }
                | crate::commands::mcp::McpCommand::Import { .. }
                | crate::commands::mcp::McpCommand::Refresh
                | crate::commands::mcp::McpCommand::Install { .. } => true,
                _ => false,
            };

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
                ..crate::types::ChatEntry::assistant(format!("{}", e))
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

async fn git_wrapper(args: Vec<String>) -> CommandResult {
    let cmd = clap::Command::new("commit-and-push");
    let cmd = crate::commands::git::GitCommand::augment_subcommands(cmd);

    let cli_args = std::iter::once("commit-and-push".to_string())
        .chain(std::iter::once("commit-and-push".to_string()))
        .chain(args.into_iter());

    match cmd.try_get_matches_from(cli_args) {
        Ok(matches) => {
            let git_cmd = crate::commands::git::GitCommand::from_arg_matches(&matches)
                .map_err(|e| e.to_string())?;
            crate::commands::git::execute_git_command(git_cmd)
                .await
                .map_err(|e| e.to_string())
        }
        Err(e) => Err(e.render().to_string()),
    }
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
            ctx.state.sandbox_enabled = true;
            if crate::core::sandbox::SandboxManager::is_available() {
                "Sandbox enabled\n\nSandbox will isolate file system and network access for command execution.".to_string()
            } else {
                let help = crate::core::sandbox::SandboxManager::get_installation_help();
                format!(
                    "Sandbox not available\n\n{}\n\nPlease follow the steps above to install and try again.",
                    help.join("\n")
                )
            }
        }
        "off" | "disable" => {
            ctx.state.sandbox_enabled = false;
            "Sandbox disabled\n\nCommands will execute directly without isolation protection."
                .to_string()
        }
        "help" | "install" => {
            let help = crate::core::sandbox::SandboxManager::get_installation_help();
            help.join("\n")
        }
        "status" | _ => {
            let enabled = ctx.state.sandbox_enabled;
            let available = crate::core::sandbox::SandboxManager::is_available();

            let mode = if available {
                #[cfg(target_os = "linux")]
                {
                    "bubblewrap (Linux 命名空间隔离)"
                }
                #[cfg(target_os = "macos")]
                {
                    "Seatbelt (macOS 进程隔离)"
                }
                #[cfg(target_os = "windows")]
                {
                    "WSL2 + bubblewrap (Linux 子系统)"
                }
                #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
                {
                    "不支持"
                }
            } else {
                "不可用"
            };

            let help_hint = if !available {
                "\n\n使用 /sandbox help 查看安装指南"
            } else {
                ""
            };

            format!(
                "沙箱状态\n\n状态: {}\n模式: {}{}",
                if enabled {
                    "已启用 "
                } else {
                    "已禁用 ⭕"
                },
                mode,
                help_hint
            )
        }
    };

    ctx.state.chat_history.push(crate::types::ChatEntry {
        is_streaming: Some(false),
        ..crate::types::ChatEntry::assistant(message)
    });

    Ok(())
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
    summary.push(format!("Code Structure Index Complete"));
    summary.push(format!(""));
    summary.push(format!("Directory: {}", dir.display()));
    summary.push(format!("Files indexed: {}", file_count));
    summary.push(format!("⏱ Time: {:.2}s", elapsed.as_secs_f64()));

    if error_count > 0 {
        summary.push(format!(" Errors: {}", error_count));
    }

    summary.push(format!(""));
    summary.push(format!("Index Statistics:"));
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
        "status" | _ => {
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

    /// `handle_command` 的函数体源码。
    ///
    /// 为什么要读源码：`ALL_COMMANDS` 里的命令一旦漏了 `match` 分支，行为是
    /// **静默**的 —— `is_declared_pending()` 只认 `category == "Pending"`，
    /// 其余孤儿会照常出现在 `/help` 和补全里，敲下去才报 Unknown command。
    /// `/eval` 就这样活了很久。这条规则没法用"调一遍"来测（`/commit`、
    /// `/login` 之类真的会跑 git、开浏览器），所以退一步守住"声明必须有分支"
    /// 这个可静态判定的部分。
    fn handle_command_body() -> &'static str {
        const SOURCE: &str = include_str!("mod.rs");
        let start = SOURCE
            .find("pub async fn handle_command(")
            .expect("handle_command must exist");
        let rest = &SOURCE[start..];
        let end = rest.find("\n}\n").expect("handle_command body end");
        &rest[..end]
    }

    /// 从 `match` 分支里抠出所有字符串字面量（命令名没有转义字符）。
    fn dispatched_names() -> Vec<&'static str> {
        let body = handle_command_body();
        let mut names = Vec::new();
        let mut rest = body;
        while let Some(open) = rest.find('"') {
            let after = &rest[open + 1..];
            let Some(close) = after.find('"') else {
                break;
            };
            names.push(&after[..close]);
            rest = &after[close + 1..];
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
}
