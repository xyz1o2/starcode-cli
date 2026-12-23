//! 命令隔离：Bash 启用时通过原生运行时构造 Command，复用 shell 的流式与取消生命周期。
//! Linux/macOS 支持项目写入、必要系统只读路径与禁网；失败不自动降级。
//! WSL/OpenSandbox/SmolVM 保留独立运行时，但不代表当前宿主 Bash 已接线。
pub mod config;
pub mod proxy;
pub mod runtime;
pub mod session;

#[cfg(any(target_os = "linux", test))]
pub mod bubblewrap;

#[cfg(any(target_os = "macos", test))]
pub mod seatbelt;

#[cfg(target_os = "windows")]
pub mod bubblewrap_windows;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod smolvm;

// Windows uses WSL2 which is Linux, so we reuse bubblewrap
// Docker Desktop on Windows also uses WSL2 as backend

pub mod opensandbox;

pub use config::{SandboxConfig, SandboxMode};
pub use runtime::{SandboxError, SandboxResult, SandboxRuntime};

/// Sandbox manager for executing commands in isolated environments
pub struct SandboxManager {
    config: SandboxConfig,
    runtime: Box<dyn SandboxRuntime>,
}

impl SandboxManager {
    /// 只探测已接入 Bash 的原生后端，不启动 WSL 子进程。
    pub fn native_available() -> bool {
        #[cfg(target_os = "linux")]
        return bubblewrap::BubblewrapRuntime::is_available();
        #[cfg(target_os = "macos")]
        return std::path::Path::new("/usr/bin/sandbox-exec").is_file();
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        false
    }

    /// 项目级隔离配置；工作目录必须在项目内，网络一律关闭。
    pub fn project_command(
        root: &std::path::Path,
        cwd: &std::path::Path,
        command: &str,
    ) -> Result<tokio::process::Command, SandboxError> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let root = root.canonicalize()?;
            let cwd = cwd.canonicalize()?;
            if root.parent().is_none() || !cwd.starts_with(&root) {
                return Err(SandboxError::ConfigError(crate::core::i18n::t1(
                    "sandbox.cwd_escape",
                )));
            }
            #[cfg(target_os = "linux")]
            let mode = SandboxMode::Bubblewrap;
            #[cfg(target_os = "macos")]
            let mode = SandboxMode::Seatbelt;
            let mut config = SandboxConfig::new(mode).with_read_write(root);
            config.workdir = Some(cwd);
            config.network.allow_localhost = false;
            #[cfg(target_os = "linux")]
            let system_paths = ["/usr", "/bin", "/lib", "/lib64", "/etc/ld.so.cache"];
            #[cfg(target_os = "macos")]
            let system_paths = ["/System", "/usr", "/bin", "/sbin", "/dev/null"];
            for path in system_paths {
                let path = std::path::PathBuf::from(path);
                if path.exists() {
                    config = config.with_read_only(path);
                }
            }
            Self::new(config)?.runtime.build_command(command)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (root, cwd, command);
            Err(SandboxError::UnsupportedPlatform(crate::core::i18n::t1(
                "sandbox.unavailable",
            )))
        }
    }

    /// Create a new sandbox manager with the given configuration
    pub fn new(config: SandboxConfig) -> Result<Self, SandboxError> {
        let runtime = Self::create_runtime(&config)?;
        Ok(Self { config, runtime })
    }

    /// Create appropriate runtime based on configuration and platform
    fn create_runtime(config: &SandboxConfig) -> Result<Box<dyn SandboxRuntime>, SandboxError> {
        match config.mode {
            #[cfg(target_os = "linux")]
            SandboxMode::Bubblewrap => Ok(Box::new(bubblewrap::BubblewrapRuntime::new(config)?)),
            #[cfg(target_os = "macos")]
            SandboxMode::Seatbelt => Ok(Box::new(seatbelt::SeatbeltRuntime::new(config)?)),
            #[cfg(target_os = "windows")]
            SandboxMode::Docker => {
                // Windows uses WSL2 which provides Linux environment
                // We check for WSL2 and use bubblewrap inside it
                if Self::is_wsl2_available() {
                    Ok(Box::new(bubblewrap_windows::BubblewrapRuntime::new(
                        config,
                    )?))
                } else {
                    Err(SandboxError::NotAvailable(
                        Self::get_installation_help().join("\n"),
                    ))
                }
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            SandboxMode::SmolVM => Ok(Box::new(smolvm::SmolVMRuntime::new(config)?)),
            SandboxMode::OpenSandbox => Ok(Box::new(opensandbox::OpenSandboxRuntime::new(config)?)),
            SandboxMode::None => Ok(Box::new(runtime::NoopRuntime::new())),
            #[allow(unreachable_patterns)]
            _ => Err(SandboxError::UnsupportedPlatform(format!(
                "Sandbox mode {:?} not supported on this platform",
                config.mode
            ))),
        }
    }

    /// Execute a command in the sandbox
    pub async fn execute(
        &self,
        command: &str,
        timeout_secs: Option<u64>,
    ) -> Result<SandboxResult, SandboxError> {
        self.runtime.execute(command, timeout_secs).await
    }

    /// Check if WSL2 is available (Windows only)
    #[cfg(target_os = "windows")]
    fn is_wsl2_available() -> bool {
        which::which("wsl").is_ok()
    }

    /// 独立后端的可用性；不代表 Bash 已接线，Bash 必须检查 native_available。
    pub fn is_available() -> bool {
        #[cfg(target_os = "linux")]
        {
            bubblewrap::BubblewrapRuntime::is_available()
        }
        #[cfg(target_os = "macos")]
        {
            seatbelt::SeatbeltRuntime::is_available()
        }
        #[cfg(target_os = "windows")]
        {
            // Windows needs WSL2 which provides Linux environment
            Self::is_wsl2_available() && bubblewrap_windows::BubblewrapRuntime::is_available()
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            false
        }
    }

    /// Get installation help for current platform
    pub fn get_installation_help() -> Vec<String> {
        #[cfg(target_os = "linux")]
        {
            vec![
                "Linux sandbox requires bubblewrap".to_string(),
                "".to_string(),
                "Installation commands:".to_string(),
                "  sudo apt install bubblewrap  # Debian/Ubuntu".to_string(),
                "  sudo dnf install bubblewrap  # Fedora".to_string(),
                "  sudo pacman -S bubblewrap    # Arch".to_string(),
            ]
        }
        #[cfg(target_os = "macos")]
        {
            vec![
                "macOS sandbox uses the built-in sandbox-exec".to_string(),
                "".to_string(),
                "No additional installation required, system is already supported.".to_string(),
            ]
        }
        #[cfg(target_os = "windows")]
        {
            vec![
                "Windows sandbox requires WSL2 (Windows Subsystem for Linux)".to_string(),
                "".to_string(),
                "WSL2 provides a complete Linux kernel with bubblewrap isolation support."
                    .to_string(),
                "".to_string(),
                "Installation steps:".to_string(),
                "  1. Open PowerShell as Administrator".to_string(),
                "  2. Run: wsl --install".to_string(),
                "  3. Restart your computer".to_string(),
                "  4. Open WSL terminal and run: sudo apt install bubblewrap".to_string(),
                "".to_string(),
                "Or use winget:".to_string(),
                "  winget install Microsoft.WSL".to_string(),
                "".to_string(),
                "Note: Docker Desktop also uses WSL2, it will work after installation.".to_string(),
            ]
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            vec!["Sandbox is not supported on this platform".to_string()]
        }
    }

    /// Get the current configuration
    pub fn config(&self) -> &SandboxConfig {
        &self.config
    }
}
