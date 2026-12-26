//! 工具选择的**单一决策表**。
//!
//! # 为什么需要这个模块
//!
//! 以前"某个活儿该用哪个工具"这句话被手抄在四个地方：
//!
//! - `system-prompt-tool-guidance.md` 的表格 + Workflow 段
//! - `tool-description-codebase_search.md` 自己的正文
//! - `tool-description-repomap.md` 的 `NOT for` 段
//! - `tool-description-projectmap.md` 的 `NOT for` 段（同上）
//!
//! 四份没有任何校验，于是它们各自漂移。最致命的一次漂移：目录表写着
//! 「Search **by meaning** | CodebaseSearch」，而 CodebaseSearch 自己的描述写着
//! 「Lexical, **NOT** meaning-based —— exact strings use Grep」。模型在同一段 system
//! prompt 里同时被告知两件相反的事，裁决权归**离调用点最近**的那份（工具 schema），
//! 于是它选 Grep。工具就这么永远不触发。
//!
//! 现在这张表是**代码里的唯一真相**：
//! - `tool_list::render` 从这里渲染出模型看到的那张表（md 里的手写表格已删除）；
//! - 每个 `tool-description-*.md` 在 frontmatter 里用 `routing: <slot.id>` 声明
//!   **它主张的职责槽**；多个槽用逗号分隔，测试强制"一个槽有且只有一个主张者"。
//!   同一个工具可按模式承担多个槽，例如 CodebaseSearch 的 lexical / structure。
//!
//! 于是"两个工具抢同一个活儿"和"某个活儿没人认领"都会直接让测试变红，
//! 不再依赖人眼去比对四份文案。

/// 一个职责槽：某类活儿唯一的主管工具。
///
/// `id` 同时是：
/// 1. 描述文件 frontmatter 里 `routing:` 字段的取值；
/// 2. 文案一致性测试的比对键。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteSlot {
    /// 稳定标识，出现在 `tool-description-*.md` 的 frontmatter 里。
    pub id: &'static str,
    /// 这一槽负责的活儿（渲染进模型看到的表格，也是判分依据）。
    pub job: &'static str,
    /// 唯一的主管工具（用注册名）。
    pub primary: &'static str,
    /// "绝不要绕道 bash 做这件事"的提醒；没有就写 `—`。
    pub never_via_bash: &'static str,
}

/// 全部职责槽。顺序即渲染顺序，按"读 → 找 → 改 → 验"组织。
pub const ROUTING_MATRIX: &[RouteSlot] = &[
    RouteSlot {
        id: "read-known-file",
        job: "Read a file you already know the path of",
        primary: "Read",
        never_via_bash: "`cat`, `head`, `tail`",
    },
    RouteSlot {
        id: "read-known-text-batch",
        job: "Read several known small text files with the same options; use Read for targeted ranges",
        primary: "ReadManyFiles",
        never_via_bash: "`cat`",
    },
    RouteSlot {
        id: "exact-content",
        job: "Exact string, symbol or regex inside file contents",
        primary: "Grep",
        never_via_bash: "`grep`, `rg`",
    },
    RouteSlot {
        id: "ranked-cross-file-locate",
        job: "You know the rough domain words but not the exact token, and want the top-ranked regions across many files instead of every match",
        primary: "CodebaseSearch",
        never_via_bash: "—",
    },
    RouteSlot {
        id: "file-name",
        job: "Find files by name / glob pattern",
        primary: "Glob",
        never_via_bash: "`find`",
    },
    RouteSlot {
        id: "call-structure",
        job: "Callers, callees and change impact for a known symbol (mode=structure, query=symbol)",
        primary: "CodebaseSearch",
        never_via_bash: "—",
    },
    RouteSlot {
        id: "repo-map",
        job: "Learn the repository's real symbol names before searching for them",
        primary: "RepoMap",
        never_via_bash: "—",
    },
    RouteSlot {
        id: "project-overview",
        job: "Statistical overview of what this repo contains",
        primary: "ProjectMap",
        never_via_bash: "—",
    },
    RouteSlot {
        id: "edit-one",
        job: "Change one site in a file you have read",
        primary: "Edit",
        never_via_bash: "`sed`, `awk`",
    },
    RouteSlot {
        id: "edit-many",
        job: "Change several coupled sites in one pass",
        primary: "MultiEdit",
        never_via_bash: "`sed`, `awk`",
    },
    RouteSlot {
        id: "create-file",
        job: "Create a new file",
        primary: "Write",
        never_via_bash: "`echo >`",
    },
    RouteSlot {
        id: "list-directory",
        job: "List a directory",
        primary: "LS",
        never_via_bash: "`ls`",
    },
    RouteSlot {
        id: "run-command",
        job: "Run builds, tests, package installs, git",
        primary: "Bash",
        never_via_bash: "—",
    },
    RouteSlot {
        id: "track-work",
        job: "Track multi-step work",
        primary: "TodoWrite",
        never_via_bash: "—",
    },
    RouteSlot {
        id: "check-compile",
        job: "Run project-selected compile / lint checks",
        primary: "Bash",
        never_via_bash: "—",
    },
    RouteSlot {
        id: "run-tests",
        job: "Run project-selected tests",
        primary: "Bash",
        never_via_bash: "—",
    },
    RouteSlot {
        id: "discover-long-tail",
        job: "Find a long-tail tool you don't already know by name",
        primary: "ToolSearch",
        never_via_bash: "—",
    },
];

/// 按 id 取槽。
pub fn slot(id: &str) -> Option<&'static RouteSlot> {
    ROUTING_MATRIX.iter().find(|s| s.id == id)
}

/// 某槽的主管工具；槽不存在返回 `None`。
pub fn primary_for(id: &str) -> Option<&'static str> {
    slot(id).map(|s| s.primary)
}

/// 渲染成模型看到的那张表（markdown）。
pub fn render_matrix_markdown() -> String {
    let mut out =
        String::from("| Job | Tool | Never via bash |\n|------|------|----------------|\n");
    for s in ROUTING_MATRIX {
        out.push_str(&format!(
            "| {} | `{}` | {} |\n",
            s.job, s.primary, s.never_via_bash
        ));
    }
    out.trim_end().to_string()
}

/// Workflow 按任务目标指导分析或实现，工具选择由矩阵推导。
///
/// 这段话以前也是手写的，并且和表格一起漂移过。现在它由矩阵推导：
/// 定位步骤点名 lexical / structure / exact / file-name 各槽的
/// 主管工具，槽换了这里自动跟着换。
pub fn render_workflow_markdown() -> String {
    let ranked = primary_for("ranked-cross-file-locate").unwrap_or("CodebaseSearch");
    let structure = primary_for("call-structure").unwrap_or("CodebaseSearch");
    let exact = primary_for("exact-content").unwrap_or("Grep");
    let by_name = primary_for("file-name").unwrap_or("Glob");
    let read = primary_for("read-known-file").unwrap_or("Read");
    let read_batch = primary_for("read-known-text-batch").unwrap_or("ReadManyFiles");
    let edit_one = primary_for("edit-one").unwrap_or("Edit");
    let edit_many = primary_for("edit-many").unwrap_or("MultiEdit");
    let command = primary_for("run-command").unwrap_or("Bash");

    format!(
        "## Workflow\n\
         Follow the user's requested deliverable. For analysis, exploration, explanation, or review, locate and read relevant code, trace relationships, and report findings with file references. Editing steps apply to an implementation request.\n\
         1. **Locate** — when you know the rough domain words but not the exact token and you want the\n   \
         most relevant regions across the codebase, call `{ranked}` in default lexical mode: it ranks and fuses matches\n   \
         so you get the important files, not every hit. For exact string/symbol/regex content\n   \
         matches, use `{exact}`. For callers/callees or impact, use `{structure}` with mode=structure and query=known symbol. For file names use `{by_name}`.\n\
         2. **Read** — `{read}` the relevant range; use `{read_batch}` for several known small text files with the same options.\n   \
         Wait for the `{read}` or `{read_batch}` results before preparing edits that depend on them.\n   \
         Batch only independent operations; never batch a read with an edit that depends on its unseen result.\n\
         3. **Report or implement** — for analysis and review, report what the inspected code supports and identify unresolved questions. When the user requests changes, use `{edit_one}` for one change or `{edit_many}` when changes are coupled across sites.\n\
         4. **Verify changes** — for implementation, read project instructions and build/test/lint configuration, choose commands relevant to the changed scope, and run them via `{command}`.\n   \
         Do not assume a language or impose a check-before-test order. Report commands, actual exit codes, scope, and checks not run; never invent a pass for unavailable, unfinished, or unexecuted checks.\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// 槽 id 唯一且职责非空；同一个工具可以用不同模式承担多个槽。
    #[test]
    fn slot_ids_are_unique_and_jobs_are_nonempty() {
        let mut ids = HashSet::new();
        for s in ROUTING_MATRIX {
            assert!(ids.insert(s.id), "重复的槽 id: {}", s.id);
            assert!(!s.job.trim().is_empty(), "槽 {} 没有描述活儿", s.id);
        }
    }

    /// 每个槽的主管工具都必须是一个注册名，且有对应的 `tool-description-*.md`。
    /// 没有描述文件的工具 = 模型只看到一行 schema 短句，等于没人解释。
    #[test]
    fn every_slot_primary_has_a_description_file() {
        for s in ROUTING_MATRIX {
            assert!(
                crate::core::prompts::tool_descriptions::tool_description_filename(s.primary)
                    .is_some(),
                "槽 `{}` 的主管工具 {:?} 没有 tool-description 映射",
                s.id,
                s.primary
            );
            assert!(
                crate::core::prompts::tool_descriptions::resolve_tool_description(s.primary)
                    .is_some(),
                "槽 `{}` 的主管工具 {:?} 解析不出 schema 描述",
                s.id,
                s.primary
            );
        }
    }

    #[test]
    fn workflow_mentions_the_three_locate_tools() {
        let wf = render_workflow_markdown();
        for tool in ["CodebaseSearch", "Grep", "Glob", "Read"] {
            assert!(wf.contains(tool), "Workflow 段点名了 {tool}：\n{wf}");
        }
    }

    #[test]
    fn workflow_waits_for_reads_and_batches_only_independent_operations() {
        let workflow = render_workflow_markdown();
        for expected in [
            "Wait for the `Read` or `ReadManyFiles` results before preparing edits that depend on them",
            "Batch only independent operations",
            "never batch a read with an edit that depends on its unseen result",
        ] {
            assert!(
                workflow.contains(expected),
                "Workflow 缺少依赖顺序约束 {expected}: {workflow}"
            );
        }
        assert!(!workflow.contains("Then edit in the same response"));
    }

    #[test]
    fn structure_route_uses_codebase_search_without_lexical_veto() {
        assert_eq!(primary_for("call-structure"), Some("CodebaseSearch"));
        assert_eq!(
            primary_for("ranked-cross-file-locate"),
            Some("CodebaseSearch")
        );
        let matrix = render_matrix_markdown();
        let workflow = render_workflow_markdown();
        assert!(matrix.contains("mode=structure"));
        assert!(workflow.contains("mode=structure"));
        assert!(workflow.contains("query=known symbol"));
        assert!(!matrix.contains("CodeGraph"));
        assert!(!workflow.contains("CodeGraph"));
    }

    #[test]
    fn verification_routes_and_bash_frontmatter_agree() {
        let routing = tool_descriptions::resolve_tool_routing("Bash").expect("Bash routing");
        let claims: HashSet<&str> = routing.split(',').map(str::trim).collect();
        assert_eq!(
            claims,
            HashSet::from(["run-command", "check-compile", "run-tests"])
        );
        for id in claims {
            assert_eq!(primary_for(id), Some("Bash"));
        }
        let workflow = render_workflow_markdown();
        for expected in [
            "For analysis, exploration, explanation, or review",
            "Editing steps apply to an implementation request",
            "build/test/lint configuration",
            "via `Bash`",
            "Do not assume a language",
            "actual exit codes",
            "scope",
            "checks not run",
            "never invent a pass",
        ] {
            assert!(
                workflow.contains(expected),
                "Workflow missing {expected}: {workflow}"
            );
        }
        for retired in ["GetDiagnostics", "RunTests"] {
            assert!(!render_matrix_markdown().contains(retired));
            assert!(!workflow.contains(retired));
        }
    }

    #[test]
    fn rendered_matrix_lists_every_slot() {
        let md = render_matrix_markdown();
        for s in ROUTING_MATRIX {
            assert!(md.contains(s.primary), "表格漏了 {}", s.primary);
        }
    }

    // ── 一致性守卫：让"四份文案各说各话"不再可能悄悄发生 ──────────────────────

    use crate::core::prompts::tool_descriptions;

    /// **每个槽有且只有一个主张者。**
    ///
    /// 矩阵与描述文件必须认领相同职责；多个模式可以共享一个工具，
    /// 但两个工具抢同一个槽（或一个槽没人认领）仍然报错。
    #[test]
    fn every_slot_has_exactly_one_claimer() {
        let claims = tool_descriptions::declared_routing_claims();

        for s in ROUTING_MATRIX {
            let claimers: Vec<&str> = claims
                .iter()
                .filter(|(_, routing, _)| routing == s.id)
                .map(|(f, _, _)| f.as_str())
                .collect();

            assert_eq!(
                claimers.len(),
                1,
                "槽 `{}`（{}）有 {} 个主张者：{:?}。一个槽只能有一个主管工具，\
                 否则模型会收到互相矛盾的指令并退回最保守的那个（Grep）。",
                s.id,
                s.job,
                claimers.len(),
                claimers
            );
            assert!(
                tool_descriptions::resolve_tool_routing(s.primary)
                    .is_some_and(|routing| routing.split(',').any(|id| id.trim() == s.id)),
                "槽 `{}` 的主管工具是 {}，但它的描述文件没有声明 routing: {}",
                s.id,
                s.primary,
                s.id
            );
        }
    }

    /// 没有任何描述文件可以声明矩阵里不存在的槽。
    /// 挡住"描述文件自己发明了一个职责，模型照着走但矩阵不知道"。
    #[test]
    fn no_description_file_claims_an_unknown_slot() {
        for (filename, routing, tools) in tool_descriptions::declared_routing_claims() {
            assert!(
                slot(&routing).is_some(),
                "{filename} 声明了矩阵里不存在的槽 `routing: {routing}`（工具 {tools:?}）"
            );
        }
    }

    /// 声明了槽的文件必须真的被某个工具用上——否则是复制粘贴留下的孤儿描述，
    /// 而它照样会进 prompt bundle 干扰模型。
    #[test]
    fn every_routing_claim_belongs_to_a_real_tool() {
        for (filename, routing, tools) in tool_descriptions::declared_routing_claims() {
            assert!(
                !tools.is_empty(),
                "{filename} 声明了 `routing: {routing}`，但没有任何注册工具映射到这个描述文件"
            );
        }
    }
}
