/// 扩展命令管理市场索引和已登记扩展；类型筛选只读取登记表，不代表市场分类。
/// 命令在调用方的异步任务中执行，文件操作由市场和登记表管理对象负责，错误向上传递。
/// 实际 MCP 配置的动态列表由 `/mcp list` 提供。
use crate::core::extensions::marketplace::Marketplace;
use crate::core::extensions::registry::ExtensionRegistryManager;
use crate::core::extensions::types::*;
use crate::core::i18n;

pub async fn execute_extension_command(args: &[&str]) -> Result<String, String> {
    let registry = ExtensionRegistryManager::new();
    let marketplace = Marketplace::new();
    execute_extension_command_with(args, &registry, &marketplace).await
}

/// 真正的实现。两个管理对象由调用方给 —— 单测拿它们指向临时目录，
/// 否则 `/extension install` 会往开发者自己的 `~/.star/extensions` 里装东西。
pub(crate) async fn execute_extension_command_with(
    args: &[&str],
    registry: &ExtensionRegistryManager,
    marketplace: &Marketplace,
) -> Result<String, String> {
    if args.is_empty() {
        return Ok(extension_help());
    }

    match args[0] {
        "list" => cmd_list(registry),
        "market" | "marketplace" => cmd_market(marketplace),
        "install" | "add" => {
            if args.len() < 2 {
                return Err("Usage: /extension install <name>".to_string());
            }
            cmd_install(marketplace, args[1]).await
        }
        "uninstall" | "remove" | "rm" => {
            if args.len() < 2 {
                return Err("Usage: /extension uninstall <name>".to_string());
            }
            cmd_uninstall(marketplace, args[1])
        }
        "enable" => {
            if args.len() < 2 {
                return Err("Usage: /extension enable <name>".to_string());
            }
            cmd_enable(registry, args[1])
        }
        "disable" => {
            if args.len() < 2 {
                return Err("Usage: /extension disable <name>".to_string());
            }
            cmd_disable(registry, args[1])
        }
        // 帮助文案写的是 `search`，分支名却曾经是 `Grep` —— 照着提示敲的命令
        // 会落到 Unknown subcommand。`search` 是正名，其余保留为别名。
        "search" | "Grep" | "find" => {
            if args.len() < 2 {
                return Err("Usage: /extension search <query>".to_string());
            }
            cmd_search(marketplace, &args[1..].join(" "))
        }
        "info" | "show" => {
            if args.len() < 2 {
                return Err("Usage: /extension info <name>".to_string());
            }
            cmd_info(registry, args[1])
        }
        "skills" => cmd_list_by_type(registry, "skill"),
        "plugins" => cmd_list_by_type(registry, "plugin"),
        "mcp" => cmd_list_by_type(registry, "mcp"),
        "help" => Ok(extension_help()),
        _ => Err(format!(
            "Unknown subcommand: '{}'. Run '/extension help' for usage.",
            args[0]
        )),
    }
}

fn extension_help() -> String {
    format!(
        "{}\n{}",
        i18n::t1("cmd.extension.help"),
        i18n::t1("cmd.extension.registry_hint")
    )
}

fn cmd_list(registry: &ExtensionRegistryManager) -> Result<String, String> {
    let entries = registry.list_all();

    if entries.is_empty() {
        return Ok(format!(
            "{}\n\n{}",
            i18n::t1("cmd.extension.registry_empty"),
            i18n::t1("cmd.extension.registry_hint")
        ));
    }

    let mut output = i18n::t1("cmd.extension.registry_title");

    for entry in &entries {
        output.push_str(&format!(
            "   {:<20} {:<8} v{}\n",
            entry.name, entry.extension_type, entry.version
        ));
    }

    output.push_str(&format!("\nTotal: {} extensions", entries.len()));
    output.push_str("\n\n");
    output.push_str(&i18n::t1("cmd.extension.registry_hint"));
    Ok(output)
}

fn cmd_list_by_type(
    registry: &ExtensionRegistryManager,
    type_name: &str,
) -> Result<String, String> {
    let ext_type = match type_name {
        "skill" => ExtensionType::Skill,
        "plugin" => ExtensionType::Plugin,
        "mcp" => ExtensionType::Mcp,
        _ => return Err(format!("Unknown type: {}", type_name)),
    };

    let entries = registry.list_by_type(&ext_type);

    let mut output = if entries.is_empty() {
        i18n::t1("cmd.extension.type_empty").replace("{type}", type_name)
    } else {
        i18n::t1("cmd.extension.type_title").replace("{type}", type_name)
    };

    for entry in &entries {
        output.push_str(&format!("   {:<20} v{}\n", entry.name, entry.version));
    }

    output.push_str("\n\n");
    output.push_str(&i18n::t1("cmd.extension.registry_hint"));
    Ok(output)
}

fn cmd_market(marketplace: &Marketplace) -> Result<String, String> {
    // 只读一次索引；没有精选项时展示真实索引内容，不能把非空市场画成空白。
    let entries = marketplace.list_all();
    let has_featured = entries.iter().any(|entry| entry.featured);
    let mut output = i18n::t1("cmd.extension.market_title");

    if entries.is_empty() {
        output.push_str(&i18n::t1("cmd.extension.market_empty"));
    } else {
        output.push_str(&if has_featured {
            i18n::t1("cmd.extension.market_featured")
        } else {
            i18n::t1("cmd.extension.market_available")
        });

        for entry in entries
            .iter()
            .filter(|entry| !has_featured || entry.featured)
        {
            output.push_str(&format!(
                "  {:<20} {:<8} v{} - {}\n",
                entry.name, entry.extension_type, entry.version, entry.description
            ));
        }
    }

    output.push_str(&i18n::t1("cmd.extension.market_hint"));
    output.push_str(&i18n::t1("cmd.extension.registry_hint"));
    Ok(output)
}

async fn cmd_install(marketplace: &Marketplace, name: &str) -> Result<String, String> {
    let result = marketplace.install(name).await?;
    Ok(result.message)
}

fn cmd_uninstall(marketplace: &Marketplace, name: &str) -> Result<String, String> {
    let result = marketplace.uninstall(name)?;
    Ok(result.message)
}

fn cmd_enable(registry: &ExtensionRegistryManager, name: &str) -> Result<String, String> {
    registry.set_enabled(name, true)?;
    Ok(format!("Extension '{}' enabled", name))
}

fn cmd_disable(registry: &ExtensionRegistryManager, name: &str) -> Result<String, String> {
    registry.set_enabled(name, false)?;
    Ok(format!("Extension '{}' disabled", name))
}

fn cmd_search(marketplace: &Marketplace, query: &str) -> Result<String, String> {
    let results = marketplace.search(query);

    if results.is_empty() {
        return Ok(format!("No extensions found for '{}'", query));
    }

    let mut output = format!("Search results for '{}':\n\n", query);

    for entry in &results {
        output.push_str(&format!(
            "  {:<20} {:<8} v{} - {}\n",
            entry.name, entry.extension_type, entry.version, entry.description
        ));
    }

    output.push_str(&format!("\nFound {} extensions", results.len()));
    Ok(output)
}

fn cmd_info(registry: &ExtensionRegistryManager, name: &str) -> Result<String, String> {
    let entry = registry
        .get(name)
        .ok_or_else(|| format!("Extension '{}' not found", name))?;

    let mut output = format!("Extension: {}\n\n", entry.name);
    output.push_str(&format!("  Type:      {:?}\n", entry.extension_type));
    output.push_str(&format!("  Version:   {}\n", entry.version));
    output.push_str(&format!("  Source:    {}\n", entry.source));
    output.push_str(&format!(
        "  Enabled:   {}\n",
        if entry.enabled { "yes" } else { "no" }
    ));
    output.push_str(&format!(
        "  Installed: {}\n",
        chrono::DateTime::from_timestamp(entry.installed_at, 0)
            .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
            .unwrap_or_else(|| "unknown".to_string())
    ));

    Ok(output)
}

/// 单测用的隔离环境：安装落点与市场缓存都在临时目录里。
#[cfg(test)]
struct Sandbox {
    _dir: tempfile::TempDir,
    registry: ExtensionRegistryManager,
    marketplace: Marketplace,
}

#[cfg(test)]
impl Sandbox {
    fn new() -> Self {
        i18n::reset_for_tests();
        let dir = tempfile::tempdir().unwrap();
        let extensions = dir.path().join("extensions");
        let market = dir.path().join("marketplace");
        Self {
            registry: ExtensionRegistryManager::with_root(&extensions),
            marketplace: Marketplace::with_roots(&extensions, &market),
            _dir: dir,
        }
    }

    fn root(&self) -> &std::path::Path {
        self._dir.path()
    }

    async fn run(&self, args: &[&str]) -> Result<String, String> {
        execute_extension_command_with(args, &self.registry, &self.marketplace).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, extension_type: ExtensionType, featured: bool) -> MarketplaceEntry {
        MarketplaceEntry {
            name: name.to_string(),
            version: "1.0.0".to_string(),
            description: "Search expert fixture".to_string(),
            author: "fixture".to_string(),
            extension_type,
            source: "unused-in-display-tests".to_string(),
            tags: vec!["fixture".to_string()],
            downloads: 0,
            stars: 0,
            featured,
        }
    }

    #[test]
    fn registry_list_rows_preserve_spacing_for_enabled_and_disabled_entries() {
        let sb = Sandbox::new();
        sb.registry
            .register("fixture", ExtensionType::Skill, "local", "1.2.3")
            .unwrap();
        for enabled in [true, false] {
            sb.registry.set_enabled("fixture", enabled).unwrap();
            let all = cmd_list(&sb.registry).unwrap();
            assert_eq!(
                all,
                format!(
                    "{}   {:<20} {:<8} v1.2.3\n\nTotal: 1 extensions\n\n{}",
                    i18n::t1("cmd.extension.registry_title"),
                    "fixture",
                    ExtensionType::Skill,
                    i18n::t1("cmd.extension.registry_hint")
                )
            );
            let skills = cmd_list_by_type(&sb.registry, "skill").unwrap();
            assert_eq!(
                skills,
                format!(
                    "{}   {:<20} v1.2.3\n\n\n{}",
                    i18n::t1("cmd.extension.type_title").replace("{type}", "skill"),
                    "fixture",
                    i18n::t1("cmd.extension.registry_hint")
                )
            );
        }
    }

    fn cache_entries(sb: &Sandbox, entries: Vec<MarketplaceEntry>) {
        sb.marketplace
            .save_index(&MarketplaceIndex {
                version: 1,
                updated_at: "2026-01-01T00:00:00Z".to_string(),
                entries,
            })
            .unwrap();
    }

    /// 只在临时目录创建本地仓库；配置随命令传入，不修改用户配置或访问网络。
    fn cache_local_skill(sb: &Sandbox) {
        let repo = sb.root().join("source-repo");
        let hooks = sb.root().join("empty-hooks");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&hooks).unwrap();
        std::fs::write(repo.join("SKILL.md"), "# Search fixture\n\nLocal skill.\n").unwrap();
        for args in [
            vec!["init", "--template="],
            vec!["add", "SKILL.md"],
            vec!["commit", "--no-gpg-sign", "-m", "Add fixture skill"],
        ] {
            let output = std::process::Command::new("git")
                .arg("-c")
                .arg("user.name=Extension Fixture")
                .arg("-c")
                .arg("user.email=fixture@example.invalid")
                .arg("-c")
                .arg(format!("core.hooksPath={}", hooks.display()))
                .arg("-c")
                .arg("commit.gpgSign=false")
                .arg("-c")
                .arg("tag.gpgSign=false")
                .args(&args)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let mut skill = entry("search", ExtensionType::Skill, true);
        skill.source = repo.to_str().unwrap().to_string();
        cache_entries(sb, vec![skill]);
    }

    #[tokio::test]
    async fn no_arguments_prints_the_help() {
        let sb = Sandbox::new();
        let out = sb.run(&[]).await.unwrap();
        assert!(out.contains("/extension install <name>"), "{out}");
        assert!(out.contains(&i18n::t1("cmd.extension.help")), "{out}");
        assert!(
            out.contains(&i18n::t1("cmd.extension.registry_hint")),
            "{out}"
        );
        assert!(out.contains("/mcp list"), "{out}");
    }

    #[tokio::test]
    async fn an_unknown_subcommand_names_itself_and_points_at_help() {
        let sb = Sandbox::new();
        let err = sb.run(&["bogus"]).await.unwrap_err();
        assert!(err.contains("Unknown subcommand: 'bogus'"), "{err}");
        assert!(err.contains("/extension help"), "{err}");
    }

    /// 每个需要参数的子命令都必须先报用法，而不是拿空名字去查注册表。
    #[tokio::test]
    async fn subcommands_that_need_a_name_report_their_usage() {
        let sb = Sandbox::new();
        for (sub, usage) in [
            ("install", "Usage: /extension install <name>"),
            ("uninstall", "Usage: /extension uninstall <name>"),
            ("enable", "Usage: /extension enable <name>"),
            ("disable", "Usage: /extension disable <name>"),
            ("search", "Usage: /extension search <query>"),
            ("info", "Usage: /extension info <name>"),
        ] {
            let err = sb.run(&[sub]).await.unwrap_err();
            assert_eq!(err, usage, "subcommand {sub}");
        }
    }

    /// 帮助文案里的 `search` 曾经走不通（分支名是 `Grep`）。三种写法都要能
    /// 命中同一段逻辑，否则照提示敲的命令会报 Unknown subcommand。
    #[tokio::test]
    async fn search_is_reachable_through_every_documented_spelling() {
        let sb = Sandbox::new();
        for sub in ["search", "Grep", "find"] {
            let out = sb.run(&[sub, "definitely-nothing"]).await.unwrap();
            assert!(
                out.contains("No extensions found for 'definitely-nothing'"),
                "{sub}: {out}"
            );
        }
    }

    #[tokio::test]
    async fn search_joins_multi_word_queries_and_reports_counts() {
        let sb = Sandbox::new();
        cache_entries(
            &sb,
            vec![entry("query-fixture", ExtensionType::Skill, false)],
        );
        let out = sb.run(&["search", "search", "expert"]).await.unwrap();
        assert!(out.contains("Search results for 'search expert'"), "{out}");
        assert!(out.contains("query-fixture"), "{out}");
        assert!(out.contains("Found 1 extensions"), "{out}");
    }

    #[tokio::test]
    async fn market_lists_featured_entries_and_the_browse_hints() {
        let sb = Sandbox::new();
        cache_entries(
            &sb,
            vec![
                entry("featured-fixture", ExtensionType::Skill, true),
                entry("ordinary-fixture", ExtensionType::Plugin, false),
            ],
        );
        let out = sb.run(&["market"]).await.unwrap();
        assert!(
            out.starts_with(&i18n::t1("cmd.extension.market_title")),
            "{out}"
        );
        assert!(
            out.contains(&i18n::t1("cmd.extension.market_featured")),
            "{out}"
        );
        assert!(out.contains("featured-fixture"), "{out}");
        assert!(!out.contains("ordinary-fixture"), "{out}");
        assert!(out.contains("/extension search <query>"), "{out}");
        assert!(out.contains("/extension install <name>"), "{out}");
        assert!(
            out.contains(&i18n::t1("cmd.extension.registry_hint")),
            "{out}"
        );
        assert!(out.contains("/mcp list"), "{out}");
    }

    /// 缺少索引和显式空索引都必须有清晰空状态，不得回退到伪造的默认项目。
    #[tokio::test]
    async fn missing_or_empty_market_index_reports_an_empty_state() {
        let sb = Sandbox::new();
        for cached in [false, true] {
            if cached {
                cache_entries(&sb, Vec::new());
            }
            let out = sb.run(&["market"]).await.unwrap();
            assert!(
                out.contains(&i18n::t1("cmd.extension.market_empty")),
                "{out}"
            );
            assert!(
                !out.contains(&i18n::t1("cmd.extension.market_featured")),
                "{out}"
            );
            assert!(
                !out.contains(&i18n::t1("cmd.extension.market_available")),
                "{out}"
            );
            assert!(out.contains("/mcp list"), "{out}");
            assert!(sb.marketplace.list_all().is_empty());
            assert!(sb.registry.list_all().is_empty());
        }
    }

    #[tokio::test]
    async fn market_without_featured_entries_shows_real_index_entries() {
        let sb = Sandbox::new();
        cache_entries(
            &sb,
            vec![
                entry("ordinary-skill", ExtensionType::Skill, false),
                entry("ordinary-plugin", ExtensionType::Plugin, false),
                entry("ordinary-mcp", ExtensionType::Mcp, false),
            ],
        );
        let out = sb.run(&["market"]).await.unwrap();
        assert!(
            out.contains(&i18n::t1("cmd.extension.market_available")),
            "{out}"
        );
        assert!(
            !out.contains(&i18n::t1("cmd.extension.market_empty")),
            "{out}"
        );
        assert!(
            !out.contains(&i18n::t1("cmd.extension.market_featured")),
            "{out}"
        );
        for name in ["ordinary-skill", "ordinary-plugin", "ordinary-mcp"] {
            assert!(out.contains(name), "{out}");
        }
        // 市场索引中的项目不应被当成已登记扩展或实际 MCP 配置。
        for (command, kind) in [("skills", "skill"), ("plugins", "plugin"), ("mcp", "mcp")] {
            let listed = sb.run(&[command]).await.unwrap();
            assert!(
                listed.contains(&i18n::t1("cmd.extension.type_empty").replace("{type}", kind)),
                "{listed}"
            );
            assert!(!listed.contains("ordinary-"), "{listed}");
            assert!(listed.contains("/mcp list"), "{listed}");
        }
    }

    #[tokio::test]
    async fn an_empty_registry_says_how_to_browse() {
        let sb = Sandbox::new();
        let out = sb.run(&["list"]).await.unwrap();
        assert!(
            out.contains(&i18n::t1("cmd.extension.registry_empty")),
            "{out}"
        );
        assert!(out.contains("/extension market"), "{out}");
    }

    /// 安装 → 列表 → 详情 → 禁用 → 卸载，全链路走一遍；每一步都要在
    /// 临时目录里留下可验证的痕迹。
    #[tokio::test]
    async fn install_list_info_disable_uninstall_round_trip() {
        let sb = Sandbox::new();
        cache_local_skill(&sb);

        let installed = sb.run(&["install", "search"]).await.unwrap();
        assert!(installed.contains("installed successfully"), "{installed}");
        assert!(
            sb.root().join("extensions/skills/search/SKILL.md").exists(),
            "skill body must be written"
        );
        assert!(sb
            .root()
            .join("extensions/skills/search/manifest.json")
            .exists());

        let listed = sb.run(&["list"]).await.unwrap();
        assert!(listed.contains("search"), "{listed}");
        assert!(listed.contains("skill"), "{listed}");
        assert!(listed.contains("Total: 1 extensions"), "{listed}");

        let skills = sb.run(&["skills"]).await.unwrap();
        assert!(
            skills.contains(&i18n::t1("cmd.extension.type_title").replace("{type}", "skill")),
            "{skills}"
        );
        assert!(skills.contains("search"), "{skills}");

        let info = sb.run(&["info", "search"]).await.unwrap();
        assert!(info.contains("Extension: search"), "{info}");
        assert!(info.contains("Type:      Skill"), "{info}");
        assert!(info.contains("Enabled:   yes"), "{info}");

        let disabled = sb.run(&["disable", "search"]).await.unwrap();
        assert!(
            disabled.contains("Extension 'search' disabled"),
            "{disabled}"
        );
        let info = sb.run(&["info", "search"]).await.unwrap();
        assert!(info.contains("Enabled:   no"), "{info}");

        let enabled = sb.run(&["enable", "search"]).await.unwrap();
        assert!(enabled.contains("Extension 'search' enabled"), "{enabled}");

        let removed = sb.run(&["uninstall", "search"]).await.unwrap();
        assert!(removed.contains("uninstalled"), "{removed}");
        assert!(sb
            .run(&["list"])
            .await
            .unwrap()
            .contains(&i18n::t1("cmd.extension.registry_empty")));
        assert!(!sb.root().join("extensions/skills/search").exists());
        assert!(sb.root().join("source-repo/SKILL.md").exists());
    }

    #[tokio::test]
    async fn installing_an_unknown_extension_fails_loudly() {
        let sb = Sandbox::new();
        let err = sb.run(&["install", "no-such-extension"]).await.unwrap_err();
        assert!(err.contains("not found in marketplace"), "{err}");
    }

    #[tokio::test]
    async fn enabling_or_describing_a_missing_extension_is_an_error() {
        let sb = Sandbox::new();
        assert!(sb
            .run(&["enable", "ghost"])
            .await
            .unwrap_err()
            .contains("not found"));
        assert!(sb
            .run(&["disable", "ghost"])
            .await
            .unwrap_err()
            .contains("not found"));
        assert!(sb
            .run(&["info", "ghost"])
            .await
            .unwrap_err()
            .contains("not found"));
    }

    #[tokio::test]
    async fn type_filters_only_show_their_own_kind() {
        let sb = Sandbox::new();
        let entries = vec![
            entry("skill-fixture", ExtensionType::Skill, false),
            entry("plugin-fixture", ExtensionType::Plugin, false),
            entry("mcp-fixture", ExtensionType::Mcp, false),
        ];
        cache_entries(&sb, entries.clone());
        // 只登记 fixture，不安装 MCP 或调用外部包管理器。
        for entry in entries {
            sb.registry
                .register(
                    &entry.name,
                    entry.extension_type,
                    &entry.source,
                    &entry.version,
                )
                .unwrap();
        }

        for (command, own_name) in [
            ("skills", "skill-fixture"),
            ("plugins", "plugin-fixture"),
            ("mcp", "mcp-fixture"),
        ] {
            let out = sb.run(&[command]).await.unwrap();
            for name in ["skill-fixture", "plugin-fixture", "mcp-fixture"] {
                assert_eq!(out.contains(name), name == own_name, "{command}: {out}");
            }
            assert!(
                out.contains(&i18n::t1("cmd.extension.registry_hint")),
                "{out}"
            );
        }
    }
}
