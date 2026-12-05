/// Auto 普通文件编辑快路径：只判定工作目录边界，不授予通用工具权限。
/// 同步元数据检查不读取文件正文；任何路径解析失败均交回分类器/确认链路。
/// 未存在的文件逐级解析已有祖先，不能用词法规范化掩盖符号链接越界。
use std::path::{Path, PathBuf};

use serde_json::Value;

/// MultiEdit 必须检查每一项；缺路径、空批次均不具备本地放行资格。
pub(super) fn targets(tool: &str, args: &Value) -> Option<Vec<String>> {
    if !crate::types::is_file_edit_tool(tool) {
        return None;
    }
    if tool == "MultiEdit" {
        let edits = args.get("edits")?.as_array()?;
        if edits.is_empty() {
            return None;
        }
        return edits
            .iter()
            .map(|edit| target(edit).map(str::to_owned))
            .collect();
    }
    Some(vec![target(args)?.to_owned()])
}

fn target(args: &Value) -> Option<&str> {
    args.get("file_path")
        .or_else(|| args.get("path"))
        .or_else(|| args.get("notebook_path"))
        .and_then(Value::as_str)
        .filter(|path| !path.trim().is_empty())
}

/// 不复用 AcceptEdits 的工具名白名单：Auto 的本地授权必须有实际路径边界。
pub(super) fn allowed(tool: &str, args: &Value, cwd: Option<&Path>) -> bool {
    let Some(cwd) = cwd else { return false };
    let Ok(root) = cwd.canonicalize() else {
        return false;
    };
    let Some(paths) = targets(tool, args) else {
        return false;
    };
    paths.iter().all(|raw| {
        // Edit/Write 使用跨平台路径归一，其余编辑工具直接 join；与执行端同口径。
        let path = if matches!(tool, "Edit" | "Write") {
            crate::core::utils::paths::resolve_tool_path(cwd, raw)
        } else {
            cwd.join(raw)
        };
        // 即使当前工具会折叠 ..，也不为带父目录穿越的调用启用快路径。
        if Path::new(raw)
            .components()
            .any(|c| c == std::path::Component::ParentDir)
        {
            return false;
        }
        let Some(real) = resolve_new_path(&path) else {
            return false;
        };
        path.starts_with(cwd)
            && real.starts_with(&root)
            && !protected(&path)
            && !protected(&real)
            && !super::super::auto_mode::dangerous_patterns::is_system_path(&real.to_string_lossy())
    })
}

/// 只对 NotFound 追溯父目录；悬空链接、权限错误和循环不能当成新文件放行。
fn resolve_new_path(path: &Path) -> Option<PathBuf> {
    let mut ancestor = path;
    let mut missing = Vec::new();
    loop {
        match ancestor.canonicalize() {
            Ok(mut real) => {
                for part in missing.iter().rev() {
                    real.push(part);
                }
                return Some(real);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match ancestor.symlink_metadata() {
                    Ok(_) => return None,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return None,
                }
                missing.push(ancestor.file_name()?.to_os_string());
                ancestor = ancestor.parent()?;
            }
            Err(_) => return None,
        }
    }
}

/// 保守保护控制文件、运行配置及密钥；不是把所有点文件都视为危险。
/// `.star` 是本项目运行配置边界，刻意比参考客户端多保护一项。
fn protected(path: &Path) -> bool {
    const COMPONENTS: &[&str] = &[
        ".git",
        ".claude",
        ".star",
        ".config",
        ".vscode",
        ".idea",
        ".husky",
        ".cargo",
        ".devcontainer",
        ".yarn",
        ".mvn",
        ".ssh",
    ];
    if path.components().any(|part| {
        COMPONENTS.iter().any(|name| {
            part.as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case(name)
        })
    }) {
        return true;
    }
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return true;
    };
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        ".gitconfig"
            | ".gitmodules"
            | ".git-credentials"
            | ".npmrc"
            | ".yarnrc"
            | ".yarnrc.yml"
            | ".envrc"
            | ".mcp.json"
            | ".claude.json"
            | ".bashrc"
            | ".bash_profile"
            | ".bash_login"
            | ".profile"
            | ".zshrc"
            | ".zprofile"
            | ".zshenv"
            | ".zlogin"
            | ".pam_environment"
    ) || lower == ".env"
        || lower.starts_with(".env.")
        || lower.ends_with(".pem")
        || ["id_rsa", "id_ed25519", "id_ecdsa"]
            .iter()
            .any(|stem| lower.starts_with(stem))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn new_files_and_all_edit_tools_have_a_bounded_fast_path() {
        let dir = tempfile::tempdir().unwrap();
        for tool in ["Edit", "Write", "SmartEdit", "NotebookEdit"] {
            assert!(allowed(
                tool,
                &json!({"file_path":"src/new/file.rs"}),
                Some(dir.path())
            ));
        }
        assert!(allowed(
            "MultiEdit",
            &json!({"edits":[{"file_path":"a"},{"file_path":"b"}]}),
            Some(dir.path())
        ));
        for args in [
            json!({}),
            json!({"file_path":""}),
            json!({"file_path":"../outside"}),
        ] {
            assert!(!allowed("Edit", &args, Some(dir.path())));
        }
        for args in [
            json!({"edits":[]}),
            json!({"edits":[{"file_path":"a"},{}]}),
            json!({"edits":[{"file_path":"a"},{"file_path":"../b"}]}),
        ] {
            assert!(!allowed("MultiEdit", &args, Some(dir.path())));
        }
    }

    #[test]
    fn protected_paths_and_sibling_prefix_are_not_fast_approved() {
        let dir = tempfile::tempdir().unwrap();
        for path in [
            ".git/config",
            ".claude/settings.json",
            ".star/settings.json",
            ".cargo/config.toml",
            ".env",
            ".npmrc",
            "keys/id_rsa",
            "keys/tls.pem",
        ] {
            assert!(
                !allowed("Write", &json!({"file_path":path}), Some(dir.path())),
                "{path}"
            );
        }
        assert!(!allowed(
            "Write",
            &json!({"file_path":format!("{}-sibling/file", dir.path().display())}),
            Some(dir.path())
        ));
        assert!(allowed(
            "Write",
            &json!({"file_path":".gitignore"}),
            Some(dir.path())
        ));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_ancestors_protected_aliases_and_dangling_links_do_not_bypass() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        symlink(outside.path(), dir.path().join("escape")).unwrap();
        symlink(outside.path().join("missing"), dir.path().join("dangling")).unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        symlink(dir.path().join(".git"), dir.path().join("alias")).unwrap();
        for path in [
            "escape/new/file",
            "dangling/file",
            "alias/config",
            "escape/../file",
        ] {
            assert!(
                !allowed("Write", &json!({"file_path":path}), Some(dir.path())),
                "{path}"
            );
        }
        std::fs::create_dir(dir.path().join("src")).unwrap();
        symlink(dir.path().join("src"), dir.path().join("local")).unwrap();
        assert!(allowed(
            "Write",
            &json!({"file_path":"local/new"}),
            Some(dir.path())
        ));
    }
}
