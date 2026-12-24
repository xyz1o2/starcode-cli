use once_cell::sync::Lazy;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, RwLock};

/// `.star` 状态目录名。所有路径拼接统一走本模块，避免调用点散落字面量。
pub const STAR_DIR: &str = ".star";
/// 忽略规则/相对路径判断使用的 `.star/` 前缀（POSIX 分隔符）。
pub const STAR_DIR_PREFIX: &str = ".star/";
/// 项目级忽略文件名。
pub const STARIGNORE_FILE: &str = ".starignore";
/// Git 自身忽略规则文件名。
pub const GITIGNORE_FILE: &str = ".gitignore";
/// 敏感文件与外部工具共享配置文件名。
pub const GITCONFIG_FILE: &str = ".gitconfig";
pub const GITMODULES_FILE: &str = ".gitmodules";
pub const GIT_CREDENTIALS_FILE: &str = ".git-credentials";
pub const CLAUDE_JSON_FILE: &str = ".claude.json";
/// Cursor 旧版项目规则文件名。
pub const CURSORRULES_FILE: &str = ".cursorrules";
/// 项目根 MCP 配置文件名。
pub const MCP_JSON_FILE: &str = ".mcp.json";
/// 工具原子写临时文件后缀与扩展名。
pub const STAR_TMP_SUFFIX: &str = ".star_tmp";
pub const STAR_TMP_EXTENSION: &str = "star_tmp";
/// `/torch` 写入探测文件名前缀。
pub const STAR_WRITE_PROBE_PREFIX: &str = ".star-write-probe-";

/// 常见工具/依赖配置目录。Auto 编辑快路径会拒绝直接修改这些位置。
pub const CONFIG_DIR: &str = ".config";
pub const VSCODE_DIR: &str = ".vscode";
pub const IDEA_DIR: &str = ".idea";
pub const HUSKY_DIR: &str = ".husky";
pub const CARGO_DIR: &str = ".cargo";
pub const DEVCONTAINER_DIR: &str = ".devcontainer";
pub const YARN_DIR: &str = ".yarn";
pub const MVN_DIR: &str = ".mvn";
pub const SSH_DIR: &str = ".ssh";

/// 常见 shell / 包管理器配置文件。
pub const NPMRC_FILE: &str = ".npmrc";
pub const YARNRC_FILE: &str = ".yarnrc";
pub const YARNRC_YML_FILE: &str = ".yarnrc.yml";
pub const ENVRC_FILE: &str = ".envrc";
pub const BASHRC_FILE: &str = ".bashrc";
pub const BASH_PROFILE_FILE: &str = ".bash_profile";
pub const BASH_LOGIN_FILE: &str = ".bash_login";
pub const PROFILE_FILE: &str = ".profile";
pub const ZSHRC_FILE: &str = ".zshrc";
pub const ZPROFILE_FILE: &str = ".zprofile";
pub const ZSHENV_FILE: &str = ".zshenv";
pub const ZLOGIN_FILE: &str = ".zlogin";
pub const PAM_ENVIRONMENT_FILE: &str = ".pam_environment";
pub const ENV_FILE: &str = ".env";
pub const ENV_FILE_PREFIX: &str = ".env.";
pub const PEM_SUFFIX: &str = ".pem";
pub const SSH_PRIVATE_KEY_STEMS: &[&str] = &["id_rsa", "id_ed25519", "id_ecdsa"];

/// Auto 编辑快路径的目录级保护清单（大小写不敏感）。
pub const PROTECTED_EDIT_COMPONENTS: &[&str] = &[
    GIT_DIR,
    CLAUDE_DIR,
    STAR_DIR,
    CONFIG_DIR,
    VSCODE_DIR,
    IDEA_DIR,
    HUSKY_DIR,
    CARGO_DIR,
    DEVCONTAINER_DIR,
    YARN_DIR,
    MVN_DIR,
    SSH_DIR,
];

/// Auto 编辑快路径的文件级保护清单（大小写不敏感）。
pub const PROTECTED_EDIT_FILES: &[&str] = &[
    GITCONFIG_FILE,
    GITMODULES_FILE,
    GIT_CREDENTIALS_FILE,
    NPMRC_FILE,
    YARNRC_FILE,
    YARNRC_YML_FILE,
    ENVRC_FILE,
    MCP_JSON_FILE,
    CLAUDE_JSON_FILE,
    BASHRC_FILE,
    BASH_PROFILE_FILE,
    BASH_LOGIN_FILE,
    PROFILE_FILE,
    ZSHRC_FILE,
    ZPROFILE_FILE,
    ZSHENV_FILE,
    ZLOGIN_FILE,
    PAM_ENVIRONMENT_FILE,
];

/// 兼容工具配置目录名（只统一路径布局，不改变各适配器语义）。
pub const GIT_DIR: &str = ".git";
pub const GIT_DIR_PREFIX: &str = ".git/";
/// 依赖与构建产物目录，遍历、索引和仓库发现统一跳过。
pub const NODE_MODULES_DIR: &str = "node_modules";
pub const TARGET_DIR: &str = "target";
pub const CLAUDE_DIR: &str = ".claude";
pub const CLAUDE_PLUGIN_DIR: &str = ".claude-plugin";
pub const STARCODE_DIR: &str = ".starcode";
pub const CODEX_DIR: &str = ".codex";
pub const CURSOR_DIR: &str = ".cursor";
pub const GEMINI_DIR: &str = ".gemini";
pub const STAR_PLUGIN_DIR: &str = ".star-plugin";
pub const STAR_PLUGIN_MANIFEST_REL: &str = ".star-plugin/plugin.json";
pub const CLAW_PLUGIN_MANIFEST_REL: &str = ".claw-plugin/plugin.json";
pub const CODEX_PLUGIN_MANIFEST_REL: &str = ".codex-plugin/plugin.json";

/// 安全存储未配置自定义路径时的默认显示值。
pub const DEFAULT_SECURE_STORAGE_PATH: &str = "~/.star/secure_storage.json";

pub const GOOGLE_ACCOUNTS_FILENAME: &str = "google_accounts.json";

/// 小写十六进制编码。
///
/// sha2 0.11 / digest 0.11 的 `finalize()` 返回 `hybrid_array::Array`，
/// 它不再实现 `LowerHex`，所以 `format!("{:x}", ..)` 编译不过。
/// 这里手写编码以替代，保证输出与旧版 `GenericArray` 的 `{:x}` 完全一致
/// （小写、无 `0x` 前缀）。
pub fn to_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

/// SHA-256 摘要的小写十六进制串。
/// 等价于旧版的 `format!("{:x}", hasher.finalize())`。
pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    to_hex_lower(&hasher.finalize())
}

pub fn tildeify_path(path: &str) -> String {
    if let Some(home) = dirs::home_dir() {
        if let Some(home_str) = home.to_str() {
            if path.starts_with(home_str) {
                return path.replacen(home_str, "~", 1);
            }
        }
    }
    path.to_string()
}

pub fn shorten_path(file_path: &str, max_len: usize) -> String {
    if file_path.len() <= max_len {
        return file_path.to_string();
    }

    // Try to preserve filename
    let path = Path::new(file_path);
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        if name.len() >= max_len {
            // Filename itself is too long, just truncate end
            return format!("...{}", &file_path[file_path.len() - (max_len - 3)..]);
        }

        let remaining = max_len - name.len() - 4; // 3 for "..." + 1 for separator
        if remaining > 0 {
            return format!(
                "...{}{}{}",
                std::path::MAIN_SEPARATOR,
                &file_path[file_path.len() - remaining..file_path.len() - name.len()],
                name
            );
        }
    }

    format!("...{}", &file_path[file_path.len() - (max_len - 3)..])
}

pub fn make_relative(path: &Path, base: &Path) -> PathBuf {
    path.strip_prefix(base).unwrap_or(path).to_path_buf()
}

pub fn escape_path(path: &str) -> String {
    path.replace(" ", "\\ ")
}

pub fn unescape_path(path: &str) -> String {
    path.replace("\\ ", " ")
}

pub fn get_project_hash(path: &Path) -> String {
    sha256_hex(path.to_string_lossy().as_bytes())
}

pub fn is_subpath(path: &Path, base: &Path) -> bool {
    path.starts_with(base)
}

static CURRENT_DIR_CACHE: OnceLock<RwLock<&'static PathBuf>> = OnceLock::new();

fn current_dir_cache() -> &'static RwLock<&'static PathBuf> {
    CURRENT_DIR_CACHE.get_or_init(|| {
        let initial = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        RwLock::new(Box::leak(Box::new(initial)))
    })
}

/// Process working directory, cached for callers that need a cheap `&'static`
/// path on hot rendering/tool paths.
///
/// The cache is intentionally mutable: `/cd` changes the process directory
/// while the TUI is running, and every tool, hook and status-line read must see
/// the new root immediately. `set_current_dir` is the only supported way to
/// change it; it keeps the OS directory and this cache in lockstep.
pub fn current_dir_cached() -> &'static PathBuf {
    *current_dir_cache()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Change the process working directory and refresh every path cache that is
/// derived from it.
///
/// Changes are serialized because the process directory is global. Tests that
/// only need path resolution should call the pure helpers instead of moving the
/// real process directory.
pub fn set_current_dir(path: &Path) -> Result<PathBuf, String> {
    static CHANGE_LOCK: Mutex<()> = Mutex::new(());
    let _guard = CHANGE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    std::env::set_current_dir(path).map_err(|error| {
        format!(
            "Failed to change directory to {}: {}",
            path.display(),
            error
        )
    })?;

    // `current_dir` resolves the final path (including platform-specific
    // normalization). If it unexpectedly fails after a successful chdir, keep
    // the caller-supplied path rather than leaving the cache stale.
    let actual = std::env::current_dir().unwrap_or_else(|_| path.to_path_buf());
    let leaked: &'static PathBuf = Box::leak(Box::new(actual.clone()));
    *current_dir_cache()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = leaked;

    // `.star` discovery and project-file lookups cache results by starting
    // directory. Old-project entries are still valid for their own keys, but
    // clearing them keeps a moved session from inheriting stale ancestor state.
    PROJECT_FILE_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clear();

    Ok(actual)
}

pub fn normalize_cross_platform_path(raw_path: &str) -> PathBuf {
    normalize_cross_platform_path_for_env(raw_path, detected_path_environment())
}

/// 词法规范化路径，消除 `.` 和可安全折叠的 `..`，但不解析符号链接。
pub fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();

    for component in path.components() {
        match component {
            std::path::Component::Prefix(..) | std::path::Component::RootDir => {
                normalized.push(component);
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if normalized
                    .components()
                    .next_back()
                    .is_some_and(|component| matches!(component, std::path::Component::Normal(..)))
                {
                    normalized.pop();
                } else if !normalized.has_root() {
                    // 只有"连根都没有"的相对路径才保留 `..`。
                    // 用 has_root() 而不是 is_absolute()：Windows 上 `\foo` 没有盘符，
                    // is_absolute() 是 false，于是 `/../../x` 里的 `..` 不会被截断在根上，
                    // 结果变成 `\..\..\x`，可以爬到根外面去。
                    normalized.push(component);
                }
            }
            std::path::Component::Normal(component) => normalized.push(component),
        }
    }

    normalized
}

/// `GlobalState::read_file_state` 的键。
///
/// 所有读写这张表的工具（Read / Edit / Write / multi_edit / read_many /
/// Glob / 搜索）必须用同一个函数算键。曾经各写各的：Read/Edit 走
/// `canonicalize`，而 read_many / Glob / 搜索直接把原始路径字符串塞进去。
/// 于是「Glob 浏览过 → Edit」这类流程在表里查不到记录，Edit 就报
/// 「must be read with `Read` before using `Edit`」——明明读过，却拦下来
/// 要求再读一遍。这种漏判是偶发的（只在绕过 Read 的路径下出现），所以
/// 长期没被发现。
///
/// 优先 `canonicalize`：它解符号链接、折叠 `..`、在 Windows 上统一大小写，
/// 是唯一能让「同一文件的不同写法」落到同一键上的手段。文件不存在或文件系统
/// 不支持时退回 `normalize_path`（纯词法）——此时所有调用方拿到的仍是同一份
/// 退化结果，键依然一致。
pub fn read_state_key(path: &Path) -> String {
    path.canonicalize()
        .unwrap_or_else(|_| normalize_path(path))
        .to_string_lossy()
        .to_string()
}

pub fn resolve_tool_path(base_dir: &Path, raw_path: &str) -> PathBuf {
    let normalized = normalize_cross_platform_path(raw_path);
    let resolved = if normalized.is_absolute() {
        normalized
    } else {
        base_dir.join(normalized)
    };
    normalize_path(&resolved)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathEnvironment {
    Windows,
    Wsl,
    Unix,
}

fn detected_path_environment() -> PathEnvironment {
    if cfg!(windows) {
        return PathEnvironment::Windows;
    }

    if is_running_under_wsl() {
        return PathEnvironment::Wsl;
    }

    PathEnvironment::Unix
}

fn is_running_under_wsl() -> bool {
    std::env::var_os("WSL_DISTRO_NAME").is_some()
        || std::fs::read_to_string("/proc/version")
            .map(|value| value.to_ascii_lowercase().contains("microsoft"))
            .unwrap_or(false)
}

fn normalize_cross_platform_path_for_env(raw_path: &str, env: PathEnvironment) -> PathBuf {
    match env {
        PathEnvironment::Windows => {
            if let Some(windows_path) = malformed_wsl_path_to_windows_drive_path(raw_path) {
                return windows_path;
            }
            PathBuf::from(raw_path)
        }
        PathEnvironment::Wsl => {
            if let Some(wsl_path) = malformed_windows_prefixed_wsl_path(raw_path) {
                return wsl_path;
            }
            if let Some(wsl_path) = windows_drive_path_to_wsl(raw_path) {
                return wsl_path;
            }
            PathBuf::from(raw_path)
        }
        PathEnvironment::Unix => {
            // 处理 Windows UNC 路径格式 (\\?\...)
            if let Some(unc_path) = windows_unc_path_to_unix(raw_path) {
                return unc_path;
            }
            PathBuf::from(raw_path)
        }
    }
}

/// 将 Windows UNC 路径 (\\?\...) 转换为 Unix 路径
/// 例如: \\?\H:\test\yolo_train_web -> /mnt/h/test/yolo_train_web
fn windows_unc_path_to_unix(raw_path: &str) -> Option<PathBuf> {
    // 检查是否是 UNC 路径格式
    if !raw_path.starts_with("\\\\?\\") && !raw_path.starts_with("//?/") {
        return None;
    }

    // 提取驱动器字母和路径
    let path_part = &raw_path[4..]; // 跳过 \\?\
    let normalized = path_part.replace('\\', "/");

    // 检查是否是驱动器路径 (如 H:\...)
    let bytes = normalized.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/' {
        let drive = (bytes[0] as char).to_ascii_lowercase();
        let rest = &normalized[3..];
        return Some(PathBuf::from(format!("/mnt/{}/{}", drive, rest)));
    }

    None
}

pub fn malformed_windows_prefixed_wsl_path(raw_path: &str) -> Option<PathBuf> {
    let normalized = raw_path.replace('\\', "/");
    let bytes = normalized.as_bytes();
    if bytes.len() < 8
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1] != b':'
        || bytes[2] != b'/'
        || !normalized[3..].starts_with("mnt/")
    {
        return None;
    }

    Some(PathBuf::from(format!("/{}", &normalized[3..])))
}

fn malformed_wsl_path_to_windows_drive_path(raw_path: &str) -> Option<PathBuf> {
    let normalized = raw_path.replace('\\', "/");
    let bytes = normalized.as_bytes();
    if bytes.len() < 10
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1] != b':'
        || bytes[2] != b'/'
        || !normalized[3..].starts_with("mnt/")
    {
        return None;
    }

    let drive = (bytes[0] as char).to_ascii_uppercase();
    let mounted_drive = normalized.as_bytes().get(7).copied()? as char;
    if mounted_drive.to_ascii_uppercase() != drive {
        return None;
    }

    let rest = normalized.get(8..).unwrap_or("").trim_start_matches('/');
    Some(PathBuf::from(format!("{}:/{}", drive, rest)))
}

pub fn windows_drive_path_to_wsl(raw_path: &str) -> Option<PathBuf> {
    let bytes = raw_path.as_bytes();
    if bytes.len() < 3
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1] != b':'
        || !matches!(bytes[2], b'\\' | b'/')
    {
        return None;
    }

    let drive = (bytes[0] as char).to_ascii_lowercase();
    let rest = raw_path[3..].replace('\\', "/");
    Some(PathBuf::from(format!("/mnt/{}/{}", drive, rest)))
}

/// 智能路径解析
///
/// 支持：
/// - 相对路径
/// - 绝对路径
/// - ~ 家目录
/// - 环境变量
pub fn resolve_path(path: &str) -> Result<PathBuf, String> {
    let path = path.trim();

    // 1. 处理空路径
    if path.is_empty() {
        return Err("Path is empty".to_string());
    }

    // 2. 展开 ~ (家目录)
    let path = if path.starts_with("~/") || path == "~" {
        if let Some(home) = dirs::home_dir() {
            if path == "~" {
                home
            } else {
                home.join(&path[2..])
            }
        } else {
            return Err("Cannot determine home directory".to_string());
        }
    } else {
        normalize_cross_platform_path(path)
    };

    // 3. 规范化路径
    match path.canonicalize() {
        Ok(canonical) => Ok(canonical),
        Err(_) => {
            // 如果文件不存在，至少返回绝对路径
            if path.is_absolute() {
                Ok(path)
            } else {
                Ok(current_dir_cached().join(&path))
            }
        }
    }
}

pub fn get_mcp_config_path() -> PathBuf {
    current_project_star_dir().join("mcp.json")
}

/// 给定根目录下的 `.star` 目录（直接拼接，不解析/上溯项目根）。
pub fn star_dir_at(root: &Path) -> PathBuf {
    root.join(STAR_DIR)
}

/// 给定根目录下 `.star/<relative>` 路径（直接拼接，不解析/上溯项目根）。
pub fn star_path(root: &Path, relative: &str) -> PathBuf {
    // home 是全局层；旧调用方仍传 home 时也必须遵循自定义配置根。
    if dirs::home_dir().as_deref() == Some(root) {
        return crate::core::config::storage::Storage::global_star_dir().join(relative);
    }
    star_dir_at(root).join(relative)
}

/// `.star/<relative>` 的 POSIX 风格相对路径字符串。
pub fn star_relative_path(relative: &str) -> String {
    format!("{STAR_DIR}/{relative}")
}

pub fn project_star_dir(project_root: &Path) -> PathBuf {
    star_dir_at(&resolve_project_root(project_root))
}

/// 两个已存在目录是否指向同一位置；Windows 8.3 短路径（`ADMINI~1`）与长路径
/// 不能只靠字面比较，否则全局 `~/.star` 会被误认成「项目自己的 `.star`」。
pub(crate) fn same_dir(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// 缓存 find_project_file_upwards 的结果，避免启动时重复遍历目录树
/// 在 WSL2/NFS/网络文件系统上，每次 exists() 调用都可能涉及昂贵的内核往返
static PROJECT_FILE_CACHE: Lazy<Mutex<HashMap<(PathBuf, Vec<String>), Option<PathBuf>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

pub fn find_project_file_upwards(start: &Path, candidates: &[&str]) -> Option<PathBuf> {
    // 检查缓存
    let cache_key = {
        let owned_candidates: Vec<String> = candidates.iter().map(|&s| s.to_string()).collect();
        (start.to_path_buf(), owned_candidates)
    };
    {
        let cache = PROJECT_FILE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(result) = cache.get(&cache_key) {
            return result.clone();
        }
    }

    let home = dirs::home_dir();
    let git_root = start
        .ancestors()
        .find(|dir| dir.join(GIT_DIR).exists())
        .map(Path::to_path_buf);

    for dir in start.ancestors() {
        for candidate in candidates {
            let path = dir.join(candidate);
            if path.exists() {
                let result = Some(path);
                let mut cache = PROJECT_FILE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
                cache.insert(cache_key, result.clone());
                return result;
            }
        }

        if git_root.as_deref() == Some(dir) {
            break;
        }

        if git_root.is_none()
            && home.as_deref().is_some_and(|home| same_dir(home, dir))
            && dir != start
        {
            break;
        }
    }

    let mut cache = PROJECT_FILE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.insert(cache_key, None);
    None
}

pub fn find_nearest_existing_star_dir(start: &Path) -> Option<PathBuf> {
    find_project_file_upwards(start, &[STAR_DIR])
}

/// 向上找**项目自己**的 `.star`，跳过全局的那一个。
///
/// `~/.star` 是全局配置目录（settings、model cache、user-settings、权限授权），
/// 不是任何项目的状态目录。`Storage` 从工作目录上溯找 `.star` 是为了让子目录
/// 继承仓库根的状态（monorepo），但当项目建在 home 之下时（Linux 的
/// `~/code/foo` 尤其常见）上溯会直接撞上 `~/.star` —— 于是：
///
/// - 项目的「总是允许」授权写进了全局目录，在**别的**项目里同样生效；
/// - 反过来，任何一个项目点一次「总是允许」，home 下的所有项目一起放行。
///
/// 授权的爆炸半径必须是当前项目，所以这里把全局目录排除掉：找不到项目自己的
/// `.star` 就用 `start` 本身，让项目在自己的目录下建一个。
///
/// 全局目录的口径见 `Storage::global_star_dir()`；重定向后默认的 `~/.star`
/// 仍可能留有旧版全局状态，所以两个位置都必须排除。
pub fn find_nearest_project_star_dir(start: &Path) -> Option<PathBuf> {
    let global = crate::core::config::storage::Storage::global_star_dir();
    let legacy_global = crate::core::config::storage::Storage::default_global_star_dir();
    find_nearest_existing_star_dir(start)
        .filter(|found| !same_dir(found, &global) && !same_dir(found, &legacy_global))
}

/// 解析项目状态根。
///
/// Git 根是有明确边界的项目根，优先于某个子目录里偶然存在的 `.star`。这样从
/// `src/`、`src/core/` 等子目录启动时，后台索引、任务清单和缓存仍然落在仓库根。
/// 非 Git 目录没有可靠的根标记时，才沿用最近已有的项目 `.star`；两者都没有则
/// 使用传入目录，首次写入会在这里创建状态目录。
pub fn resolve_project_root(start: &Path) -> PathBuf {
    let start_dir = if start.is_file() {
        start.parent().unwrap_or(start)
    } else {
        start
    };

    if let Some(git_marker) = find_project_file_upwards(start_dir, &[GIT_DIR]) {
        if let Some(root) = git_marker.parent() {
            return root.to_path_buf();
        }
    }

    find_nearest_project_star_dir(start_dir)
        .and_then(|star_dir| star_dir.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| start_dir.to_path_buf())
}

pub fn current_project_star_dir() -> PathBuf {
    project_star_dir(current_dir_cached())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// sha2 0.11 迁移后手写的十六进制编码必须与旧版
    /// `format!("{:x}", Sha256::finalize())` 逐字节一致 —— checkpoint 文件名、
    /// skills 缓存目录、index.json 的键都直接由它派生，改一位就会让旧缓存全部失效。
    #[test]
    fn sha256_hex_matches_known_vectors() {
        // 三个 NIST/FIPS 180-4 标准向量 + 空串
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn to_hex_lower_is_lowercase_and_zero_padded() {
        assert_eq!(to_hex_lower(&[0x00, 0x0f, 0xff]), "000fff");
        assert_eq!(to_hex_lower(&[]), "");
    }

    #[test]
    fn normalize_path_does_not_escape_an_absolute_root() {
        assert_eq!(
            normalize_path(Path::new("/../../workspace/file.rs")),
            PathBuf::from("/workspace/file.rs")
        );
    }

    #[test]
    fn same_dir_compares_canonical_targets_not_just_spelling() {
        let dir = tempfile::tempdir().expect("tempdir");
        let alias = dir.path().join(".");
        assert!(same_dir(dir.path(), &alias));
        assert!(!same_dir(dir.path(), &dir.path().join("missing")));
    }

    #[test]
    fn star_path_helpers_compose_relative_components() {
        use std::ffi::OsStr;
        let root = Path::new("workspace").join("project");
        let star = star_dir_at(&root);
        assert_eq!(star.file_name(), Some(OsStr::new(STAR_DIR)));
        assert!(star.ends_with(STAR_DIR));
        let memory = star_path(&root, "memory.md");
        assert_eq!(memory.parent(), Some(star.as_path()));
        assert_eq!(memory.file_name(), Some(OsStr::new("memory.md")));
        assert_eq!(star_relative_path("settings.json"), ".star/settings.json");
        assert_eq!(STAR_DIR_PREFIX, ".star/");
    }

    #[test]
    fn resolve_tool_path_normalizes_relative_parent_components() {
        assert_eq!(
            resolve_tool_path(Path::new("/workspace/project"), "nested/../src/file.rs"),
            PathBuf::from("/workspace/project/src/file.rs")
        );
    }

    #[test]
    fn read_state_key_maps_path_variants_to_one_key() {
        // 同一文件的不同写法必须落到同一个键。Glob / 搜索 / read_many 写表时
        // 拿到的可能是带 `..` 或相对基准目录的路径，Edit 查表时用的是规范化后的
        // 路径；两者不一致就会明明读过却报 [edit_file_not_read]。
        let direct = read_state_key(Path::new("/workspace/project/src/lib.rs"));
        let with_dotdot =
            read_state_key(Path::new("/workspace/project/src/nested/../sub/../lib.rs"));
        assert_eq!(direct, with_dotdot);
    }

    #[test]
    fn read_state_key_matches_after_resolve_tool_path() {
        // 工具侧两步走：先 resolve_tool_path 补全成绝对路径，再 read_state_key
        // 规范化。真实文件上这两步的结果要和直接 canonicalize 一致，否则
        // 「Glob 浏览过 → Edit」的流程在表里仍然查不到记录。
        let dir = std::env::temp_dir().join("starcode_read_state_key_test");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("lib.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();

        let via_tool = read_state_key(&resolve_tool_path(&dir, "./nested/../lib.rs"));
        let canonical = file.canonicalize().unwrap();
        assert_eq!(via_tool, canonical.to_string_lossy().to_string());

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
