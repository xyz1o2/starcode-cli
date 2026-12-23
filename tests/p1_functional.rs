//! P1 独立进程回归：只操作 TEMP 项目，不修改调用者环境或真实配置。
use serde_json::{json, Value};

#[test]
fn p1_cli_resume_cannot_overwrite_tui_owned_session_and_reopens_after_release() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    let global = temp.path().join("config");
    let directory = project.join(".star/sessions");
    std::fs::create_dir_all(&directory).unwrap();
    write(
        directory.join("saved.json"),
        json!({"id":"saved","created_at":42,"chat_history":[],"agent_messages":[]}),
    );
    let before = std::fs::read(directory.join("saved.json")).unwrap();
    let owner = starcode_cli::utils::session_manager::acquire_session_lease_in(&directory, "saved")
        .unwrap();
    let output = cli(&project, &global)
        .args([
            "--resume",
            "saved",
            "-p",
            "fixture",
            "-k",
            "fixture",
            "-u",
            "http://127.0.0.1:1/v1",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("already open in another process"),
        "{stderr}"
    );
    assert_eq!(std::fs::read(directory.join("saved.json")).unwrap(), before);
    assert!(
        starcode_cli::utils::session_manager::acquire_session_lease_in(&directory, "saved")
            .is_err()
    );
    drop(owner);
    assert!(
        starcode_cli::utils::session_manager::acquire_session_lease_in(&directory, "saved").is_ok()
    );
}

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

fn cli(root: &Path, global: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_starcode-cli"));
    command
        .current_dir(root)
        .env("STAR_CONFIG_DIR", global)
        .env("STAR_LOG_ENABLED", "0")
        .env("STAR_REMOTE_DRAIN_SECS", "0")
        .env("STAR_AUTO_COMPACT", "0");
    command
}
fn write(path: PathBuf, value: Value) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
}
fn assert_ok(output: &Output) {
    assert!(
        output.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// 独立 CLI 必须真实退出；超过预算立即回收并让验收失败。
fn completed(mut child: std::process::Child) -> Output {
    let started = Instant::now();
    loop {
        if child.try_wait().unwrap().is_some() {
            return child.wait_with_output().unwrap();
        }
        if started.elapsed() > Duration::from_secs(25) {
            child.kill().unwrap();
            let output = child.wait_with_output().unwrap();
            panic!(
                "CLI exceeded 25 seconds: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// 回环 HTTP provider，返回确定性文本；只记录公开 fixture 请求。
struct ProviderFixture {
    pause: std::sync::Arc<std::sync::atomic::AtomicBool>,
    url: String,
    requests: std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    task: Option<std::thread::JoinHandle<()>>,
}
impl ProviderFixture {
    fn start() -> Self {
        use std::io::{Read, Write};
        use std::sync::{atomic::Ordering, Arc, Mutex};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let shutdown = stop.clone();
        let pause = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let waiting = pause.clone();
        let task = std::thread::spawn(move || {
            let mut connections = Vec::new();
            while !shutdown.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        socket.set_nonblocking(false).unwrap();
                        let captured = captured.clone();
                        let waiting = waiting.clone();
                        connections.push(std::thread::spawn(move || {
                            socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                            let mut bytes = Vec::new();
                            let mut buffer = [0; 4096];
                            let header_end = loop {
                                let size = socket.read(&mut buffer).unwrap();
                                if size == 0 { return; }
                                bytes.extend_from_slice(&buffer[..size]);
                                if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                                    break end + 4;
                                }
                            };
                            let headers = String::from_utf8_lossy(&bytes[..header_end]);
                            let length: usize = headers.lines().find_map(|line| {
                                let (key, value) = line.split_once(':')?;
                                key.eq_ignore_ascii_case("content-length").then(|| value.trim().parse().unwrap())
                            }).unwrap_or(0);
                            while bytes.len() < header_end + length {
                                let size = socket.read(&mut buffer).unwrap();
                                assert!(size > 0);
                                bytes.extend_from_slice(&buffer[..size]);
                            }
                            let request: Value = if length == 0 { json!({}) } else {
                                serde_json::from_slice(&bytes[header_end..header_end + length]).unwrap()
                            };
                            captured.lock().unwrap().push(request.clone());
                            let started = Instant::now();
                            while waiting.load(Ordering::SeqCst) && started.elapsed() < Duration::from_secs(10) {
                                std::thread::sleep(Duration::from_millis(5));
                            }
                            let chunk = json!({"id":"fixture","object":"chat.completion.chunk","model":"fixture",
                                "choices":[{"index":0,"delta":{"role":"assistant","content":"fixture answer"},"finish_reason":null}]});
                            let done = json!({"id":"fixture","object":"chat.completion.chunk","model":"fixture",
                                "choices":[{"index":0,"delta":{},"finish_reason":"stop"}],
                                "usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12}});
                            let (kind, body) = if request["stream"] == true {
                                ("text/event-stream", format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n"))
                            } else {
                                ("application/json", json!({"id":"fixture","object":"chat.completion","model":"fixture",
                                    "choices":[{"index":0,"message":{"role":"assistant","content":"fixture answer"},"finish_reason":"stop"}],
                                    "usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12}}).to_string())
                            };
                            let response = format!("HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                            let _ = socket.write_all(response.as_bytes());
                        }));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5))
                    }
                    Err(error) => panic!("fixture accept: {error}"),
                }
            }
            for connection in connections {
                connection.join().unwrap();
            }
        });
        Self {
            pause,
            url,
            requests,
            stop,
            task: Some(task),
        }
    }
    fn command(&self, project: &Path, global: &Path, format: &str) -> Command {
        let mut command = cli(project, global);
        let prompt = format!("fixture prompt {}", uuid::Uuid::new_v4());
        command
            .args([
                "-p",
                &prompt,
                "-k",
                "fixture",
                "-m",
                "fixture",
                "-u",
                &self.url,
                "--output-format",
                format,
                "--max-tool-rounds",
                "1",
            ])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        command
    }
}
impl Drop for ProviderFixture {
    fn drop(&mut self) {
        self.pause.store(false, std::sync::atomic::Ordering::SeqCst);
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let result = self.task.take().unwrap().join();
        if !std::thread::panicking() {
            result.unwrap();
        }
    }
}
fn result_event(output: &Output) -> Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let events: Vec<Value> = stdout
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let result = events.last().expect("actual CLI must publish result");
    assert_eq!(result["type"], "result", "{stdout}");
    result.clone()
}

#[test]
fn p1_headless_cli_formats_save_resume_and_deterministic_write_failure() {
    let fixture = ProviderFixture::start();
    let temp = tempfile::tempdir().unwrap();
    let global = temp.path().join("config");
    for format in ["stream-json", "text", "jsonl"] {
        let project = temp.path().join(format);
        std::fs::create_dir_all(&project).unwrap();
        let output = completed(
            fixture
                .command(&project, &global, format)
                .env("STAR_HEADLESS_SESSION", "off")
                .spawn()
                .unwrap(),
        );
        assert_ok(&output);
        assert!(!project.join(".star/sessions").exists());
        if format == "stream-json" {
            let result = result_event(&output);
            assert!(result["session_id"].is_null());
            assert_eq!(result["persistence"]["requested"], false);
        }
        let output = completed(
            fixture
                .command(&project, &global, format)
                .env("STAR_HEADLESS_SESSION", "1")
                .spawn()
                .unwrap(),
        );
        assert_ok(&output);
        let directory = project.join(".star/sessions");
        let id = std::fs::read_to_string(directory.join(".latest")).unwrap();
        assert!(id.starts_with("headless-"));
        let path = directory.join(format!("{id}.json"));
        let before: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(before["id"], id);
        if format == "stream-json" {
            let result = result_event(&output);
            assert_eq!(result["session_id"], id);
            assert_eq!(result["persistence"]["saved"], true);
            assert_eq!(result["task_is_error"], false);
        }
        let output = completed(
            fixture
                .command(&project, &global, format)
                .args(["--resume", &id])
                .env("STAR_HEADLESS_SESSION", "0")
                .spawn()
                .unwrap(),
        );
        assert_ok(&output);
        let after: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(
            after["chat_history"].as_array().unwrap().len()
                > before["chat_history"].as_array().unwrap().len()
        );
        assert_eq!(
            std::fs::read_to_string(directory.join(".latest")).unwrap(),
            id
        );
        // 目录代替 marker 文件：Windows 管理员也确定失败，且发生在模型任务完成之后。
        std::fs::remove_file(directory.join(".latest")).unwrap();
        std::fs::create_dir(directory.join(".latest")).unwrap();
        let output = completed(
            fixture
                .command(&project, &global, format)
                .args(["--resume", &id])
                .spawn()
                .unwrap(),
        );
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr)
            .to_ascii_lowercase()
            .contains("persistence failed"));
        if format == "stream-json" {
            let result = result_event(&output);
            assert_eq!(result["is_error"], true);
            assert_eq!(result["task_is_error"], false);
            assert_eq!(result["persistence"]["saved"], false);
            assert!(result["persistence"]["error"].is_string());
            assert!(result["session_id"].is_null());
        }
    }
    assert!(fixture.requests.lock().unwrap().len() >= 12);
    let a = temp.path().join("a");
    let b = temp.path().join("b");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    let output = completed(
        fixture
            .command(&a, &global, "stream-json")
            .arg("-d")
            .arg(&b)
            .env("STAR_HEADLESS_SESSION", "1")
            .spawn()
            .unwrap(),
    );
    assert_ok(&output);
    let id = result_event(&output)["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(b.join(format!(".star/sessions/{id}.json")).is_file());
    assert!(!a.join(".star/sessions").exists());
}

#[test]
fn p1_headless_concurrent_cli_sessions_have_unique_ids_and_release_leases() {
    let fixture = ProviderFixture::start();
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    let global = temp.path().join("config");
    std::fs::create_dir_all(&project).unwrap();
    let first = fixture
        .command(&project, &global, "stream-json")
        .env("STAR_HEADLESS_SESSION", "1")
        .spawn()
        .unwrap();
    let second = fixture
        .command(&project, &global, "stream-json")
        .env("STAR_HEADLESS_SESSION", "1")
        .spawn()
        .unwrap();
    let a = completed(first);
    let b = completed(second);
    assert_ok(&a);
    assert_ok(&b);
    let a = result_event(&a);
    let b = result_event(&b);
    assert_ne!(a["session_id"], b["session_id"]);
    let directory = project.join(".star/sessions");
    for result in [a, b] {
        let id = result["session_id"].as_str().unwrap();
        let snapshot: Value =
            serde_json::from_slice(&std::fs::read(directory.join(format!("{id}.json"))).unwrap())
                .unwrap();
        assert!(snapshot["agent_messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["role"] == "assistant"));
        assert!(
            starcode_cli::utils::session_manager::acquire_session_lease_in(&directory, id).is_ok()
        );
    }
}

#[test]
fn p1_headless_cli_remote_cancel_saves_resumable_snapshot_with_error_terminal() {
    let fixture = ProviderFixture::start();
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    let global = temp.path().join("config");
    write(
        project.join(".star/remote/inbox.jsonl"),
        json!({"protocol":"starcode.remote.v2","action":"cancel","request_id":"fixture-cancel"}),
    );
    let output = completed(
        fixture
            .command(&project, &global, "stream-json")
            .env("STAR_HEADLESS_SESSION", "1")
            .env("STAR_REMOTE_DRAIN_SECS", "1")
            .spawn()
            .unwrap(),
    );
    assert!(!output.status.success());
    let result = result_event(&output);
    assert_eq!(result["is_error"], true);
    assert_eq!(result["task_is_error"], true);
    assert_eq!(result["persistence"]["saved"], true);
    let id = result["session_id"].as_str().unwrap();
    let output = completed(
        fixture
            .command(&project, &global, "stream-json")
            .args(["--resume", id])
            .spawn()
            .unwrap(),
    );
    assert_ok(&output);
    assert_eq!(result_event(&output)["session_id"], id);
}

#[test]
fn p1_custom_root_invalid_security_configuration_fails_without_touching_sibling() {
    let fixture = ProviderFixture::start();
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    let valid = temp.path().join("valid");
    let invalid = temp.path().join("invalid");
    std::fs::create_dir_all(&project).unwrap();
    write(
        valid.join("extensions/star-extension.json"),
        json!({"plugins":[]}),
    );
    std::fs::create_dir_all(invalid.join("extensions")).unwrap();
    std::fs::write(invalid.join("extensions/star-extension.json"), "{invalid").unwrap();
    let before = std::fs::read(invalid.join("extensions/star-extension.json")).unwrap();
    let output = completed(fixture.command(&project, &valid, "text").spawn().unwrap());
    assert_ok(&output);
    let output = completed(
        fixture
            .command(&project, &invalid, "stream-json")
            .spawn()
            .unwrap(),
    );
    // headless 对 MCP/plugin 初始化失败继续主任务，但必须把解析错误暴露出来。
    assert!(String::from_utf8_lossy(&output.stderr).contains("failed to parse"));
    assert_eq!(
        std::fs::read(invalid.join("extensions/star-extension.json")).unwrap(),
        before
    );
    write(
        invalid.join("extensions/star-extension.json"),
        json!({"plugins":[]}),
    );
    std::fs::write(invalid.join("settings.json"), "{invalid").unwrap();
    let output = completed(
        fixture
            .command(&project, &invalid, "stream-json")
            .spawn()
            .unwrap(),
    );
    assert!(
        !output.status.success(),
        "invalid security settings must fail before execution"
    );
    assert_eq!(result_event(&output)["is_error"], true);
}

#[test]
fn p1_cli_session_owner_blocks_second_cli_and_process_exit_releases_lease() {
    let fixture = ProviderFixture::start();
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    let global = temp.path().join("config");
    let directory = project.join(".star/sessions");
    write(
        directory.join("saved.json"),
        json!({"id":"saved","created_at":42,"chat_history":[],"agent_messages":[]}),
    );
    let before = std::fs::read(directory.join("saved.json")).unwrap();
    fixture
        .pause
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let mut owner = fixture
        .command(&project, &global, "stream-json")
        .args(["--resume", "saved"])
        .spawn()
        .unwrap();
    let started = Instant::now();
    while fixture.requests.lock().unwrap().is_empty() {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "CLI owner must reach mock"
        );
        assert!(owner.try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = completed(
        fixture
            .command(&project, &global, "stream-json")
            .args(["--resume", "saved"])
            .spawn()
            .unwrap(),
    );
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("already open in another process"));
    assert_eq!(std::fs::read(directory.join("saved.json")).unwrap(), before);
    owner.kill().unwrap();
    assert!(!owner.wait().unwrap().success());
    fixture
        .pause
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let output = completed(
        fixture
            .command(&project, &global, "stream-json")
            .args(["--resume", "saved"])
            .spawn()
            .unwrap(),
    );
    assert_ok(&output);
    assert_eq!(result_event(&output)["session_id"], "saved");
}
#[test]
fn p1_cli_directory_export_relative_invalid_and_doctor_use_selected_project() {
    let temp = tempfile::tempdir().unwrap();
    let a = temp.path().join("a");
    let b = temp.path().join("b");
    let global = temp.path().join("config");
    for (root, name) in [(&a, "fixture_A"), (&b, "fixture_B")] {
        write(
            root.join(".star/mcp.json"),
            json!({"mcpServers":{name:{"command":"must-not-run","disabled":true}}}),
        );
        std::fs::write(root.join("AGENTS.md"), name).unwrap();
    }
    for (directory, expected) in [(None, "fixture_A"), (Some("../b"), "fixture_B")] {
        let path = temp.path().join(format!("{expected}.json"));
        let mut command = cli(&a, &global);
        if let Some(dir) = directory {
            command.args(["-d", dir]);
        }
        let output = command.args(["mcp", "export"]).arg(&path).output().unwrap();
        assert_ok(&output);
        let exported: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert!(exported["mcpServers"].get(expected).is_some());
    }
    let output = cli(&a, &global)
        .arg("-d")
        .arg(&b)
        .arg("doctor")
        .output()
        .unwrap();
    assert_ok(&output);
    assert!(String::from_utf8_lossy(&output.stdout)
        .contains(&b.join("AGENTS.md").display().to_string()));
    let output = cli(&a, &global)
        .args(["-d", "missing-directory", "mcp", "list"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let a_before = std::fs::read(a.join(".star/mcp.json")).unwrap();
    let output = cli(&a, &global)
        .arg("-d")
        .arg(&b)
        .args([
            "mcp",
            "add",
            "selected-only",
            "--command",
            "must-not-run",
            "--disabled",
        ])
        .output()
        .unwrap();
    assert_ok(&output);
    let selected: Value =
        serde_json::from_slice(&std::fs::read(b.join(".star/mcp.json")).unwrap()).unwrap();
    assert!(selected["mcpServers"]["selected-only"].is_object());
    assert_eq!(std::fs::read(a.join(".star/mcp.json")).unwrap(), a_before);
    let output = cli(&a, &global)
        .arg("-d")
        .arg(&b)
        .args(["mcp", "remove", "selected-only"])
        .output()
        .unwrap();
    assert_ok(&output);
    assert_eq!(std::fs::read(a.join(".star/mcp.json")).unwrap(), a_before);
    // Git CLI 只有写操作子命令；用 Doctor 的真实只读 Git 检查证明目标目录。
    assert!(Command::new("git")
        .arg("init")
        .arg(&b)
        .output()
        .unwrap()
        .status
        .success());
    let output = cli(&a, &global)
        .arg("-d")
        .arg(&b)
        .arg("doctor")
        .output()
        .unwrap();
    assert_ok(&output);
    let status = Command::new("git")
        .args(["-C"])
        .arg(&b)
        .args(["status", "--porcelain"])
        .output()
        .unwrap();
    assert_ok(&status);
    let output = cli(&a, &global)
        .arg("-d")
        .arg(&b)
        .arg("init")
        .output()
        .unwrap();
    assert_ok(&output);
}

/// 子进程内探测真实用户级入口；父进程不 set_var，不污染其它测试。
#[test]
fn p1_global_root_child() {
    if std::env::var_os("STAR_P1_DEFAULT_ROOT_CHILD").is_some() {
        assert_eq!(
            starcode_cli::core::config::storage::Storage::global_star_dir(),
            starcode_cli::core::config::storage::Storage::default_global_star_dir()
        );
        return;
    }
    let Some(root) = std::env::var_os("STAR_P1_ROOT_CHILD") else {
        return;
    };
    let root = PathBuf::from(root);
    use starcode_cli::core::config::{
        provider_store::ProviderStore, settings_manager::SettingsManager, storage::Storage,
    };
    assert_eq!(Storage::global_star_dir(), root);
    assert_eq!(
        starcode_cli::core::plugins::plugins_dir_scoped(Path::new("."), "user"),
        root.join("extensions")
    );
    assert_eq!(Storage::user_skills_dir(), root.join("skills"));
    assert_eq!(Storage::model_cache_path(), root.join("model-cache.json"));
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let manager = SettingsManager::new().unwrap();
        let mut settings = manager.load_user_settings().await.unwrap();
        assert_eq!(settings.default_model.as_deref(), Some("isolated-model"));
        settings.output_style = Some("concise".into());
        manager.save_user_settings(&settings).await.unwrap();
        let providers = ProviderStore::new().load().await.unwrap();
        assert!(providers.providers.is_empty());
        let plugins = starcode_cli::core::plugins::resolve_installed_plugins(Path::new("."))
            .await
            .unwrap();
        assert!(plugins.is_empty());
    });
}
#[test]
fn p1_global_root_isolated_subprocess_reads_and_writes_only_custom_root() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("isolated");
    let project = temp.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    write(
        root.join("user-settings.json"),
        json!({"settings_version":2,"default_model":"isolated-model","models":[],"providers":{}}),
    );
    write(
        root.join("extensions/star-extension.json"),
        json!({"plugins":[]}),
    );
    // 记录默认用户文件原字节，只比较而不输出其中内容。
    let default = starcode_cli::core::config::storage::Storage::default_global_star_dir();
    let files = [
        "user-settings.json",
        "extensions/star-extension.json",
        "providers.json",
    ];
    let before: Vec<_> = files
        .iter()
        .map(|name| std::fs::read(default.join(name)).ok())
        .collect();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "p1_global_root_child", "--test-threads=1"])
        .current_dir(&project)
        .env("STAR_P1_ROOT_CHILD", &root)
        .env("STAR_CONFIG_DIR", &root)
        .env("STAR_LOG_ENABLED", "0")
        .output()
        .unwrap();
    assert_ok(&output);
    for (name, expected) in files.iter().zip(before) {
        assert_eq!(
            std::fs::read(default.join(name)).ok(),
            expected,
            "default file changed: {name}"
        );
    }
    let after: Value =
        serde_json::from_slice(&std::fs::read(root.join("user-settings.json")).unwrap()).unwrap();
    assert_eq!(after["output_style"], "concise");
    // 无覆盖仍解析默认根；只检查路径，不修改真实用户文件。
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "p1_global_root_child", "--test-threads=1"])
        .current_dir(&project)
        .env_remove("STAR_CONFIG_DIR")
        .env_remove("STAR_P1_ROOT_CHILD")
        .env("STAR_P1_DEFAULT_ROOT_CHILD", "1")
        .output()
        .unwrap();
    assert_ok(&output);
}
