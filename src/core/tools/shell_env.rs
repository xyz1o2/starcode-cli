//! 会话级 shell 快照、Bash 工作目录与 Hook 环境脚本。
//!
//! 同一 Config 克隆共享状态，子会话重新绑定独立实例；不修改进程 cwd 或环境。
//! 快照通过异步锁串行初始化，生成进程有独立进程组与取消/超时收尾。
//! 运行时文件位于项目 Storage 下的私有临时目录，Drop 仅清理本实例持有的文件。

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use crate::core::config::storage::Storage;

pub const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_SCRIPT_BYTES: u64 = 256 * 1024;

/// POSIX 单引号转义；参数与脚本正文不混用。
pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// bash 与 zsh 使用各自的内建导出语法，不把 bash 的 shopt 塞给 zsh。
pub fn build_snapshot_script(snapshot: &Path, rc_files: &[PathBuf]) -> String {
    let mut script = format!(
        "__star_snapshot={}\n",
        shell_quote(&snapshot.to_string_lossy())
    );
    for rc in rc_files {
        script.push_str(&format!(
            "if [ -f {rc} ]; then . {rc} </dev/null >/dev/null 2>&1; fi\n",
            rc = shell_quote(&rc.to_string_lossy())
        ));
    }
    script.push_str(r#"
set +e +u
umask 077
{
  printf '%s\n' '# StarCode shell snapshot'
  if [ -n "${ZSH_VERSION:-}" ]; then
    for __star_fn in ${(k)functions}; do
      case "$__star_fn" in _[!_]*) continue ;; esac
      builtin typeset -f "$__star_fn"
    done
    builtin alias -L
    printf '%s\n' 'setopt aliases'
  elif [ -n "${BASH_VERSION:-}" ]; then
    while IFS= read -r __star_fn; do
      case "$__star_fn" in _[!_]*) continue ;; esac
      builtin declare -f "$__star_fn"
    done < <(builtin declare -F | awk '{print $NF}')
    builtin alias -p
    printf '%s\n' 'shopt -s expand_aliases'
  fi
  printf 'export PATH=%s\n' "$(printf '%s' "$PATH" | while IFS= read -r line || [ -n "$line" ]; do printf "'%s'" "$(printf '%s' "$line" | sed "s/'/'\\\\''/g")"; done)"
} > "$__star_snapshot"
"#);
    script
}

/// EXIT trap 保留用户 exit/失败码及 cd；输出数据与 cwd 元数据使用不同文件。
pub fn build_wrapped_unix_command(
    user_command: &str,
    snapshot: Option<&Path>,
    env_script: &str,
    cwd_file: &Path,
) -> String {
    let mut script = String::new();
    if let Some(snapshot) = snapshot {
        script.push_str(&format!(". {}\n", shell_quote(&snapshot.to_string_lossy())));
    }
    script.push_str(env_script);
    script.push_str(
        r#"
if [ -n "${BASH_VERSION:-}" ]; then
  builtin shopt -s expand_aliases
  builtin shopt -u extglob
elif [ -n "${ZSH_VERSION:-}" ]; then
  builtin setopt aliases
  builtin unsetopt extendedglob
fi
set +e +u
"#,
    );
    // 后台移交可能提前释放 cwd 临时目录；仅在目录还存在时写入，避免给背景任务制造错误。
    let trap = format!(
        "__star_status=$?; if [ -d {} ]; then builtin pwd -P > {} 2>/dev/null; fi; exit \"$__star_status\"",
        shell_quote(&cwd_file.parent().unwrap_or(Path::new(".")).to_string_lossy()),
        shell_quote(&cwd_file.to_string_lossy())
    );
    script.push_str(&format!("trap {} EXIT\n", shell_quote(&trap)));
    script.push_str(&format!("eval {}\n", shell_quote(user_command)));
    script
}

fn executable_shell(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    path.is_file()
}

pub fn resolve_unix_shell() -> (PathBuf, bool) {
    let supported = |path: &Path| {
        matches!(
            path.file_name().and_then(|n| n.to_str()),
            Some("bash" | "zsh")
        )
    };
    for name in ["STAR_SHELL", "SHELL"] {
        if let Some(path) = std::env::var_os(name).map(PathBuf::from) {
            if supported(&path) && executable_shell(&path) {
                let zsh = path.file_name().is_some_and(|n| n == "zsh");
                return (path, zsh);
            }
        }
    }
    for name in ["/bin/bash", "/usr/bin/bash", "/bin/zsh"] {
        let path = PathBuf::from(name);
        if executable_shell(&path) {
            return (path, name.ends_with("zsh"));
        }
    }
    (PathBuf::from("/bin/sh"), false)
}

#[derive(Debug)]
struct Snapshot {
    // 持有目录直到会话结束；文件不写入用户 home，沙箱内可读。
    _directory: tempfile::TempDir,
    path: PathBuf,
    shell: PathBuf,
}

#[derive(Debug)]
pub struct ShellSessionState {
    origin_dir: PathBuf,
    cwd: RwLock<PathBuf>,
    scope: String,
    snapshot: tokio::sync::Mutex<Option<Snapshot>>,
    snapshot_failed: std::sync::atomic::AtomicBool,
    session_env_dir: PathBuf,
    external_env_file: Option<PathBuf>,
    #[cfg(test)]
    snapshot_delay_ms: std::sync::atomic::AtomicU64,
    #[cfg(test)]
    snapshot_timeout_ms: std::sync::atomic::AtomicU64,
    #[cfg(test)]
    snapshot_override: RwLock<Option<PathBuf>>,
}

impl ShellSessionState {
    pub fn new(root: &Path, session_id: &str) -> Arc<Self> {
        let origin = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let scope = format!("{}-{}", safe_id(session_id), uuid::Uuid::new_v4().simple());
        let env_dir = Storage::new(root.to_path_buf())
            .star_dir()
            .join("session-env")
            .join(&scope);
        Arc::new(Self {
            cwd: RwLock::new(origin.clone()),
            origin_dir: origin,
            scope,
            snapshot: tokio::sync::Mutex::new(None),
            snapshot_failed: std::sync::atomic::AtomicBool::new(false),
            session_env_dir: env_dir,
            // 只接受 StarCode 显式配置，不自动导入外层 Claude Code 的会话脚本。
            external_env_file: std::env::var_os("STAR_ENV_FILE").map(PathBuf::from),
            #[cfg(test)]
            snapshot_delay_ms: std::sync::atomic::AtomicU64::new(0),
            #[cfg(test)]
            snapshot_timeout_ms: std::sync::atomic::AtomicU64::new(0),
            #[cfg(test)]
            snapshot_override: RwLock::new(None),
        })
    }

    #[cfg(test)]
    pub fn new_for_test(root: &Path, env_dir: PathBuf) -> Arc<Self> {
        let mut state = Self::new(root, "fixture");
        let own = Arc::get_mut(&mut state).expect("unshared fixture");
        own.session_env_dir = env_dir;
        own.external_env_file = None;
        state
    }

    #[cfg(test)]
    pub(crate) fn snapshot_override_for_test(&self) -> &RwLock<Option<PathBuf>> {
        &self.snapshot_override
    }

    #[cfg(test)]
    pub(crate) fn set_snapshot_timing_for_test(&self, delay_ms: u64, timeout_ms: u64) {
        self.snapshot_delay_ms
            .store(delay_ms, std::sync::atomic::Ordering::Relaxed);
        self.snapshot_timeout_ms
            .store(timeout_ms, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn origin_dir(&self) -> &Path {
        &self.origin_dir
    }
    pub fn cwd(&self) -> PathBuf {
        self.cwd.read().unwrap_or_else(|p| p.into_inner()).clone()
    }
    pub fn session_env_dir(&self) -> &Path {
        &self.session_env_dir
    }
    pub fn reset_cwd(&self) {
        *self.cwd.write().unwrap_or_else(|p| p.into_inner()) = self.origin_dir.clone();
    }

    pub fn ensure_cwd_exists(&self) -> (PathBuf, bool) {
        let cwd = self.cwd();
        if cwd.is_dir() {
            return (cwd, false);
        }
        self.reset_cwd();
        (self.origin_dir.clone(), true)
    }

    pub fn apply_cwd_file(&self, file: &Path) -> (Option<String>, PathBuf) {
        let raw = match std::fs::read_to_string(file) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return (None, self.cwd())
            }
            Err(error) => {
                return (
                    Some(format!("Could not read shell working directory: {error}")),
                    self.cwd(),
                )
            }
        };
        // pwd 输出的一行末尾换行不是路径的一部分，其他空白必须保留。
        let reported = PathBuf::from(raw.strip_suffix('\n').unwrap_or(&raw));
        let _ = std::fs::remove_file(file); // 私有元数据清理；目录 RAII 还会兜底。
        match reported.canonicalize() {
            Ok(path) if path.starts_with(&self.origin_dir) => {
                let previous = self.cwd();
                *self.cwd.write().unwrap_or_else(|p| p.into_inner()) = path.clone();
                let note = (path != previous)
                    .then(|| format!("Working directory is now: {}", path.display()));
                (note, path)
            }
            _ => {
                self.reset_cwd();
                (
                    Some(format!(
                        "Shell cwd was reset to {}",
                        self.origin_dir.display()
                    )),
                    self.origin_dir.clone(),
                )
            }
        }
    }

    pub fn hook_env_file_path(&self, event: &str, name: &str) -> PathBuf {
        let slug: String = event
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .map(|c| c.to_ascii_lowercase())
            .collect();
        let hash = name.bytes().fold(0xcbf29ce484222325u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
        });
        self.session_env_dir
            .join(format!("hook-{slug}-{hash:016x}.sh"))
    }

    pub fn ensure_session_env_dir(&self) -> std::io::Result<()> {
        create_private_dir(&self.session_env_dir)
    }

    pub fn session_env_script(&self) -> Result<String, String> {
        let mut files = Vec::new();
        if let Some(external) = &self.external_env_file {
            files.push(external.clone());
        }
        match std::fs::read_dir(&self.session_env_dir) {
            Ok(entries) => {
                let mut hooks = Vec::new();
                for entry in entries {
                    let entry = entry.map_err(|e| e.to_string())?;
                    let path = entry.path();
                    if path.extension().is_some_and(|e| e == "sh") {
                        if !entry.file_type().map_err(|e| e.to_string())?.is_file() {
                            return Err("Hook environment script must be a regular file".into());
                        }
                        hooks.push(path);
                    }
                }
                hooks.sort();
                files.extend(hooks);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("Cannot read hook environment directory: {error}")),
        }
        let mut script = String::new();
        for path in files {
            let size = std::fs::metadata(&path)
                .map_err(|e| format!("Cannot read environment file {}: {e}", path.display()))?
                .len();
            if size + script.len() as u64 > MAX_SCRIPT_BYTES {
                return Err("Shell environment scripts exceed the 256 KiB limit; refusing partial execution".into());
            }
            script
                .push_str(&std::fs::read_to_string(&path).map_err(|e| {
                    format!("Cannot read environment file {}: {e}", path.display())
                })?);
            script.push('\n');
        }
        Ok(script)
    }

    /// 单次初始化由异步锁串行化；等待锁和生成进程都能被取消。
    pub async fn ensure_snapshot(
        &self,
        signal: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<(Option<PathBuf>, PathBuf), String> {
        let (shell, zsh) = resolve_unix_shell();
        #[cfg(test)]
        if let Some(path) = self
            .snapshot_override
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            return Ok((Some(path), shell));
        }
        let mut cache = tokio::select! {
            biased;
            _ = async { match signal { Some(s) => s.cancelled().await, None => std::future::pending().await } } => return Err("Shell snapshot cancelled".into()),
            guard = self.snapshot.lock() => guard,
        };
        // 并发等待者也必须看到上一次初始化的失败，避免逐个等待超时。
        if self
            .snapshot_failed
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Ok((None, shell));
        }
        if let Some(snapshot) = cache.as_ref().filter(|s| s.path.is_file()) {
            return Ok((Some(snapshot.path.clone()), snapshot.shell.clone()));
        }
        // /bin/sh 只提供 POSIX 执行，不伪造支持 bash/zsh 的快照。
        if shell.file_name().is_some_and(|n| n == "sh") {
            return Ok((None, shell));
        }
        let directory = self.command_directory()?;
        let path = directory.path().join("snapshot.sh");
        let home = dirs::home_dir().unwrap_or_else(|| self.origin_dir.clone());
        let rc = if zsh {
            std::env::var_os("ZDOTDIR")
                .map(PathBuf::from)
                .unwrap_or(home)
                .join(".zshrc")
        } else {
            home.join(".bashrc")
        };
        let script = build_snapshot_script(&path, &[rc]);
        #[cfg(test)]
        let script = format!(
            "sleep {}\n{script}",
            self.snapshot_delay_ms
                .load(std::sync::atomic::Ordering::Relaxed) as f64
                / 1000.0
        );
        let mut command = tokio::process::Command::new(&shell);
        command
            .args(["-i", "-l", "-c"])
            .arg(script)
            .current_dir(&self.origin_dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        #[cfg(unix)]
        // 交互 shell 在后台进程组中仍会访问控制终端并被 SIGTTIN 挂起。
        // setsid 同时脱离终端、创建独立进程组，超时仍可按子进程 PID 清理整组。
        // SAFETY: exec 前仅调用异步信号安全的 setsid 并读取 errno。
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command
            .spawn()
            .map_err(|e| format!("Cannot start shell snapshot: {e}"))?;
        #[cfg(test)]
        let timeout = {
            let ms = self
                .snapshot_timeout_ms
                .load(std::sync::atomic::Ordering::Relaxed);
            if ms > 0 {
                Duration::from_millis(ms)
            } else {
                SNAPSHOT_TIMEOUT
            }
        };
        #[cfg(not(test))]
        let timeout = SNAPSHOT_TIMEOUT;
        let status = tokio::select! {
            biased;
            _ = async { match signal { Some(s) => s.cancelled().await, None => std::future::pending().await } } => {
                crate::core::tools::bash_tasks::terminate_process_tree(&mut child).await;
                return Err("Shell snapshot cancelled".into());
            }
            result = tokio::time::timeout(timeout, child.wait()) => match result {
                Ok(status) => status.map_err(|e| e.to_string())?,
                Err(_) => {
                    crate::core::tools::bash_tasks::terminate_process_tree(&mut child).await;
                    self.snapshot_failed.store(true, std::sync::atomic::Ordering::Release);
                    crate::utils::logging::append_debug_log_line(
                        "[ShellEnv] snapshot timed out; using login-shell fallback",
                    );
                    return Ok((None, shell));
                }
            }
        };
        if !status.success() || !path.is_file() {
            self.snapshot_failed
                .store(true, std::sync::atomic::Ordering::Release);
            crate::utils::logging::append_debug_log_line(&format!(
                "[ShellEnv] snapshot failed ({status}); using login-shell fallback"
            ));
            return Ok((None, shell));
        }
        if std::fs::metadata(&path).map_err(|e| e.to_string())?.len() > MAX_SCRIPT_BYTES {
            self.snapshot_failed
                .store(true, std::sync::atomic::Ordering::Release);
            crate::utils::logging::append_debug_log_line(
                "[ShellEnv] snapshot exceeds 256 KiB; using login-shell fallback",
            );
            return Ok((None, shell));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .map_err(|e| e.to_string())?;
        }
        *cache = Some(Snapshot {
            _directory: directory,
            path: path.clone(),
            shell: shell.clone(),
        });
        Ok((Some(path), shell))
    }

    pub fn command_directory(&self) -> Result<tempfile::TempDir, String> {
        let parent = Storage::new(self.origin_dir.clone()).star_dir().join("tmp");
        create_private_dir(&parent).map_err(|e| e.to_string())?;
        tempfile::Builder::new()
            .prefix(&format!("shell-{}-", self.scope))
            .tempdir_in(parent)
            .map_err(|e| e.to_string())
    }
}

fn create_private_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(path)
}

fn safe_id(value: &str) -> String {
    value
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(40)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_quote_preserves_quotes_spaces_and_newlines() {
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
        assert_eq!(shell_quote(" a\nb "), "' a\nb '");
    }

    #[test]
    fn sessions_do_not_share_hook_environment_files() {
        let root = tempfile::tempdir().unwrap();
        let a = ShellSessionState::new(root.path(), "one");
        let b = ShellSessionState::new(root.path(), "two");
        a.ensure_session_env_dir().unwrap();
        std::fs::write(
            a.hook_env_file_path("SessionStart", "env"),
            "export FIXTURE=one\n",
        )
        .unwrap();
        assert!(a.session_env_script().unwrap().contains("FIXTURE=one"));
        assert!(b.session_env_script().unwrap().is_empty());
    }

    #[test]
    fn oversized_environment_is_rejected_not_truncated_into_shell_code() {
        let root = tempfile::tempdir().unwrap();
        let state = ShellSessionState::new_for_test(root.path(), root.path().join("env"));
        state.ensure_session_env_dir().unwrap();
        std::fs::write(
            state.hook_env_file_path("SessionStart", "large"),
            "a".repeat(MAX_SCRIPT_BYTES as usize + 1),
        )
        .unwrap();
        assert!(state.session_env_script().is_err());
    }

    #[tokio::test]
    async fn wrapper_preserves_failure_exit_and_cwd_with_whitespace() {
        let root = tempfile::tempdir().unwrap();
        let sub = root.path().join(" space dir ");
        std::fs::create_dir(&sub).unwrap();
        let state = ShellSessionState::new_for_test(root.path(), root.path().join("env"));
        let file = root.path().join("cwd");
        let wrapper = build_wrapped_unix_command(
            &format!("cd {}; exit 7", shell_quote(&sub.to_string_lossy())),
            None,
            "",
            &file,
        );
        let result = tokio::process::Command::new("bash")
            .args(["-c", &wrapper])
            .output()
            .await
            .unwrap();
        assert_eq!(result.status.code(), Some(7));
        let (note, cwd) = state.apply_cwd_file(&file);
        assert_eq!(cwd, sub.canonicalize().unwrap());
        assert!(note.unwrap().contains("Working directory is now:"));
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn a_stuck_snapshot_times_out_once_and_falls_back_to_login_shell() {
        let root = tempfile::tempdir().unwrap();
        let state = ShellSessionState::new(root.path(), "timeout");
        state.set_snapshot_timing_for_test(2_000, 100);
        let start = std::time::Instant::now();
        let results = tokio::join!(state.ensure_snapshot(None), state.ensure_snapshot(None));
        let (snapshot2, _) = state.ensure_snapshot(None).await.unwrap();
        assert!(
            results.0.unwrap().0.is_none() && results.1.unwrap().0.is_none() && snapshot2.is_none()
        );
        assert!(start.elapsed() < Duration::from_millis(1_500));
    }

    #[tokio::test]
    async fn real_snapshot_exports_alias_function_and_path() {
        let root = tempfile::tempdir().unwrap();
        let rc = root.path().join("rc");
        std::fs::write(&rc, "alias fixture_alias='printf alias-ok'\nfixture_function() { printf function-ok; }\nexport PATH=\"/fixture/bin:$PATH\"\n").unwrap();
        let snapshot = root.path().join("snapshot");
        let script = build_snapshot_script(&snapshot, &[rc]);
        let result = tokio::process::Command::new("bash")
            .args(["-c", &script])
            .output()
            .await
            .unwrap();
        assert!(result.status.success(), "{:?}", result);
        let wrapper = build_wrapped_unix_command(
            "fixture_alias; fixture_function; printf '%s' \"$PATH\"",
            Some(&snapshot),
            "",
            &root.path().join("cwd"),
        );
        let result = tokio::process::Command::new("bash")
            .args(["-c", &wrapper])
            .output()
            .await
            .unwrap();
        assert!(result.status.success(), "{:?}", result);
        assert!(
            String::from_utf8_lossy(&result.stdout).starts_with("alias-okfunction-ok/fixture/bin:")
        );
    }
}
