//! Seatbelt sandbox runtime for macOS
//!
//! Uses Apple's Seatbelt (sandbox-exec) for process isolation:
//! - Filesystem access control
//! - Network access control
//! - Process restrictions
//!
//! Similar to StarCode's sandbox implementation on macOS.

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::process::Stdio;
use tokio::process::Command;
use tokio::time::{timeout, Duration};

use super::config::{FilesystemRule, SandboxConfig};
use super::proxy::NetworkProxy;
use super::runtime::{SandboxError, SandboxResult, SandboxRuntime};

/// Seatbelt sandbox runtime
pub struct SeatbeltRuntime {
    config: SandboxConfig,
    proxy: Option<NetworkProxy>,
    proxy_port: u16,
}

impl SeatbeltRuntime {
    /// Create a new Seatbelt runtime
    pub fn new(config: &SandboxConfig) -> Result<Self, SandboxError> {
        if !Self::is_available() {
            return Err(SandboxError::NotAvailable(
                "sandbox-exec is not available on this system".to_string(),
            ));
        }

        Ok(Self {
            config: config.clone(),
            proxy: None,
            proxy_port: 0,
        })
    }

    /// Generate the Seatbelt profile (Sandbox rules language)
    fn generate_profile(&self) -> String {
        let mut profile = String::new();

        // Start with deny all
        profile.push_str("(version 1)\n");
        profile.push_str("(deny default)\n");

        // Allow basic operations
        profile.push_str("(allow process-exec (literal \"/bin/sh\") (literal \"/bin/bash\"))\n");
        profile.push_str("(allow process-fork)\n");
        profile.push_str("(allow signal (target self))\n");
        profile.push_str("(allow sysctl-read)\n");

        // Filesystem rules
        for rule in &self.config.filesystem {
            match rule {
                FilesystemRule::ReadOnly { path, target: _ } => {
                    let path_str = path.to_string_lossy();
                    // Expand ~ to home directory
                    let expanded = shellexpand::tilde(&path_str);
                    profile.push_str(&format!("(allow file-read* (literal \"{}\"))\n", expanded));
                }
                FilesystemRule::ReadWrite { path, target: _ } => {
                    let path_str = path.to_string_lossy();
                    let expanded = shellexpand::tilde(&path_str);
                    profile.push_str(&format!("(allow file-read* (literal \"{}\"))\n", expanded));
                    profile.push_str(&format!("(allow file-write* (literal \"{}\"))\n", expanded));
                }
                FilesystemRule::Deny { path } => {
                    let path_str = path.to_string_lossy();
                    let expanded = shellexpand::tilde(&path_str);
                    profile.push_str(&format!("(deny file* (literal \"{}\"))\n", expanded));
                }
                FilesystemRule::Tmpfs {
                    mount_point,
                    size_mb: _,
                } => {
                    let path_str = mount_point.to_string_lossy();
                    profile.push_str(&format!("(allow file-read* (literal \"{}\"))\n", path_str));
                    profile.push_str(&format!("(allow file-write* (literal \"{}\"))\n", path_str));
                }
            }
        }

        // Network rules
        if self.config.network.default_action == false {
            // Deny network by default
            profile.push_str("(deny network*)\n");

            // Allow localhost if configured
            if self.config.network.allow_localhost {
                profile.push_str("(allow network-outbound (local ip4 \"127.0.0.1\"))\n");
                profile.push_str("(allow network-outbound (local ip6 \"::1\"))\n");
            }

            // Allow specific domains via proxy
            if self.proxy.is_some() {
                // Allow connections to local proxy
                profile.push_str(&format!(
                    "(allow network-outbound (local ip4 \"127.0.0.1:{}\"))\n",
                    self.proxy_port
                ));
            }
        } else {
            // Allow network by default
            profile.push_str("(allow network*)\n");
        }

        // Mach IPC services (required for macOS)
        let mach_services = [
            "com.apple.FontServices.fontservicesserver",
            "com.apple.SecurityServer",
            "com.apple.SystemConfiguration.configd",
            "com.apple.coredumpd",
            "com.apple.launchd",
            "com.apple.trustd",
            "com.apple.trustd.agent",
        ];

        for service in mach_services {
            profile.push_str(&format!(
                "(allow mach-lookup (global-name \"{}\"))\n",
                service
            ));
        }

        profile
    }

    /// Start the network proxy
    async fn start_proxy(&mut self) -> Result<(), SandboxError> {
        if self.config.network.default_action == false
            && !self.config.network.allowed_domains.is_empty()
        {
            self.proxy_port = find_available_port().await?;

            let proxy = NetworkProxy::new(&self.config.network, self.proxy_port);
            proxy
                .start()
                .await
                .map_err(|e| SandboxError::ProxyError(e.to_string()))?;
            self.proxy = Some(proxy);
        }
        Ok(())
    }
}

impl SeatbeltRuntime {
    async fn execute_internal(
        &self,
        command: &str,
        timeout_secs: Option<u64>,
    ) -> Result<SandboxResult, SandboxError> {
        let profile = self.generate_profile();

        // Create a temporary file for the profile
        let temp_dir = std::env::temp_dir();
        let profile_path = temp_dir.join(format!("starcode-sandbox-{}.sb", uuid::Uuid::new_v4()));

        {
            let mut file = std::fs::File::create(&profile_path)?;
            file.write_all(profile.as_bytes())?;
        }

        // Build environment with proxy settings
        let mut env_vars: HashMap<String, String> = HashMap::new();

        for key in &self.config.env_passthrough {
            if let Ok(value) = std::env::var(key) {
                env_vars.insert(key.clone(), value);
            }
        }

        for (key, value) in &self.config.env_set {
            env_vars.insert(key.clone(), value.clone());
        }

        // Add proxy environment variables
        if let Some(proxy) = &self.proxy {
            let addr = proxy.address();
            env_vars.insert("HTTP_PROXY".to_string(), format!("http://{}", addr));
            env_vars.insert("HTTPS_PROXY".to_string(), format!("http://{}", addr));
            env_vars.insert("ALL_PROXY".to_string(), format!("socks5://{}", addr));
        }

        // Execute with sandbox-exec
        let mut cmd = Command::new("/usr/bin/sandbox-exec");
        cmd.arg("-f").arg(&profile_path);
        cmd.arg("--");
        cmd.arg("/bin/sh");
        cmd.arg("-c");
        cmd.arg(command);

        // Set environment variables
        for (key, value) in &env_vars {
            cmd.env(key, value);
        }

        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        let start = std::time::Instant::now();

        let output = if let Some(secs) = timeout_secs {
            match timeout(Duration::from_secs(secs), cmd.output()).await {
                Ok(Ok(o)) => o,
                Ok(Err(e)) => {
                    let _ = std::fs::remove_file(&profile_path);
                    return Err(SandboxError::IoError(e));
                }
                Err(_) => {
                    let _ = std::fs::remove_file(&profile_path);
                    return Ok(SandboxResult::timeout(secs));
                }
            }
        } else {
            cmd.output().await.map_err(|e| {
                let _ = std::fs::remove_file(&profile_path);
                SandboxError::IoError(e)
            })?
        };

        // Cleanup profile file
        let _ = std::fs::remove_file(&profile_path);

        let duration = start.elapsed();
        let mut result = SandboxResult::from(output);
        result.duration = duration;

        Ok(result)
    }
}

#[async_trait::async_trait]
impl SandboxRuntime for SeatbeltRuntime {
    fn build_command(&self, command: &str) -> Result<Command, SandboxError> {
        // 不复用旧 profile 的 literal 目录规则：目录访问必须按 subpath 授权。
        let mut profile = String::from("(version 1)\n(deny default)\n(allow process*)\n(allow signal (target self))\n(allow sysctl-read)\n(allow file-read-metadata)\n");
        for rule in &self.config.filesystem {
            let (path, writable) = match rule {
                FilesystemRule::ReadOnly { path, .. } => (path, false),
                FilesystemRule::ReadWrite { path, .. } => (path, true),
                _ => {
                    return Err(SandboxError::ConfigError(
                        "Unsupported native filesystem rule".into(),
                    ))
                }
            };
            let path = path
                .to_str()
                .ok_or_else(|| SandboxError::ConfigError("Non-UTF-8 sandbox path".into()))?;
            if path.chars().any(char::is_control) {
                return Err(SandboxError::ConfigError(
                    "Control character in sandbox path".into(),
                ));
            }
            let path = path.replace('\\', "\\\\").replace('"', "\\\"");
            profile.push_str(&format!("(allow file-read* (subpath \"{path}\"))\n"));
            if writable {
                profile.push_str(&format!("(allow file-write* (subpath \"{path}\"))\n"));
            }
        }
        profile.push_str("(deny network*)\n");
        let mut cmd = Command::new("/usr/bin/sandbox-exec");
        cmd.arg("-p")
            .arg(profile)
            .arg("--")
            .arg("/bin/sh")
            .arg("-c")
            .arg(command);
        cmd.env_clear();
        for key in &self.config.env_passthrough {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        Ok(cmd)
    }

    async fn execute(
        &self,
        command: &str,
        timeout_secs: Option<u64>,
    ) -> Result<SandboxResult, SandboxError> {
        self.execute_internal(command, timeout_secs).await
    }

    fn is_available() -> bool {
        std::path::Path::new("/usr/bin/sandbox-exec").is_file()
    }

    fn name(&self) -> &'static str {
        "seatbelt"
    }

    async fn prepare(&mut self) -> Result<(), SandboxError> {
        self.start_proxy().await
    }

    async fn cleanup(&mut self) -> Result<(), SandboxError> {
        if let Some(proxy) = &self.proxy {
            proxy.stop().await;
        }
        Ok(())
    }
}

/// Find an available port for the proxy
async fn find_available_port() -> Result<u16, SandboxError> {
    use tokio::net::TcpListener;

    for port in 38080..40000 {
        let addr = format!("127.0.0.1:{}", port);
        if TcpListener::bind(&addr).await.is_ok() {
            return Ok(port);
        }
    }

    Err(SandboxError::ProxyError(
        "No available port found".to_string(),
    ))
}

#[cfg(test)]
mod command_tests {
    use super::*;

    #[test]
    fn profile_uses_subpaths_denies_network_and_escapes_path_literals() {
        let runtime = SeatbeltRuntime {
            config: SandboxConfig::new(super::super::SandboxMode::Seatbelt)
                .with_read_write(PathBuf::from("/workspace/proj\"ect")),
            proxy: None,
            proxy_port: 0,
        };
        let command = runtime.build_command("printf test").expect("wrapper");
        let args: Vec<_> = command
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy())
            .collect();
        assert_eq!(args[0], "-p");
        assert!(args[1].contains("(deny default)"));
        assert!(args[1].contains("(deny network*)"));
        assert!(args[1].contains("(subpath \"/workspace/proj\\\"ect\")"));
        assert_eq!(args.last().map(|arg| arg.as_ref()), Some("printf test"));
    }
}
