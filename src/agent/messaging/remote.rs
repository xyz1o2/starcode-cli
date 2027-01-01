//! AgentMail RemoteBridge —— 局域网/单机多进程互通（Phase 5，设计稿 §7 的落地）。
//!
//! 架构原则（`docs/03-agent-messaging.md` §7.2）：
//! - **进程内 [`AgentRouter`] 是唯一语义层**：远端消息落进本地 mailbox 后，
//!   走现成的「turn 开头 drain → user-role XML」消费路径；
//! - **无死信**：入站消息投给未注册身份 → 显式 404；出站对端不可达 /
//!   拒收 → 显式上报，绝不假装成功；
//! - **安全默认**：listener 默认绑定 `127.0.0.1`（单机多进程互通免配置）；
//!   暴露到局域网必须同时满足 显式 host 覆盖 + 共享密钥，否则拒绝启动。
//!
//! 协议：
//! - `GET /.well-known/star-agent.json` → 发现卡片（identity / inbox URL）；
//! - `POST /agent-mail/inbox`，body = [`AgentMessage`] JSON，Bearer 共享密钥
//!   （密钥未设且绑定回环时可省略）；成功 = `202 {"status":"queued"}`。
//!
//! 环境变量（对齐仓库 STAR_* 惯例）：
//! - `STAR_AGENT_PEERS`：逗号分隔的对端 base URL（如 `http://10.0.0.5:7901`）；
//! - `STAR_AGENT_MAIL_KEY`：共享密钥（入站校验 + 出站附带）；
//! - `STAR_AGENT_MAIL_HOST` / `STAR_AGENT_MAIL_PORT`（默认 `127.0.0.1:7901`）；
//! - `STAR_AGENT_MAIL_ENABLED`：入站 listener 开关（默认关）；
//! - `STAR_AGENT_DISCOVERY*` / `STAR_AGENT_MAIL_NAME`：局域网自动发现，
//!   见 [`super::discovery`]（信标不可信，出站仍需 `STAR_AGENT_DISCOVERY_FORWARD` opt-in）。
//!
//! 寻址语义（§7.2 第 3 条的完整落地）：
//! - `to = "name"`：本地单播；本地无此身份且有对端 → 扇出到全部对端；
//! - `to = "name@peer"`：**定向**投到匹配 `peer` 的对端（实例名 / instance_id /
//!   base_url 子串 / 来源 IP）；没有任何对端匹配 → 显式报错，绝不静默群发；
//! - `to = "*all"`：本地广播 + 转发到全部对端；入站把 `*all` 归一成 `*`。

use super::discovery::{
    shared_peer_directory, spawn_discovery, DiscoveredPeer, DiscoveryConfig, DiscoveryHandle,
};
use super::{AgentMessage, MailWakeupSignal, SharedAgentRouter};
use http_body_util::BodyExt;
use hyper::body::Bytes;
use hyper::{Request, Response, StatusCode};

/// 消息体上限（设计 §7.2 第 5 条：64 KB，对齐 mailbox 节流思路）。
const MAX_BODY_BYTES: usize = 64 * 1024;

/// 入站 listener 配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailServerConfig {
    pub host: String,
    pub port: u16,
    pub shared_key: Option<String>,
    pub enabled: bool,
}

impl MailServerConfig {
    /// 从环境变量读配置。默认：回环 + 7901 + 关闭。
    pub fn from_env() -> Self {
        let enabled = std::env::var("STAR_AGENT_MAIL_ENABLED")
            .ok()
            .map(|v| {
                let v = v.to_lowercase();
                !(v == "0" || v == "false" || v == "off")
            })
            .unwrap_or(false);
        Self {
            host: std::env::var("STAR_AGENT_MAIL_HOST").unwrap_or_else(|_| "127.0.0.1".into()),
            port: std::env::var("STAR_AGENT_MAIL_PORT")
                .ok()
                .and_then(|p| p.parse().ok())
                .unwrap_or(7901),
            shared_key: std::env::var("STAR_AGENT_MAIL_KEY")
                .ok()
                .filter(|k| !k.is_empty()),
            enabled,
        }
    }

    /// 安全闸门：非回环绑定必须带共享密钥，否则不能启动。
    /// （§7.2 第 5 条：暴露到局域网需要显式 host + 共享密钥两个条件。）
    pub fn is_safe_to_start(&self) -> Result<(), String> {
        if !is_loopback_host(&self.host) && self.shared_key.is_none() {
            return Err(format!(
                "STAR_AGENT_MAIL_HOST={} exposes the mail listener beyond loopback; \
                 set STAR_AGENT_MAIL_KEY to require a shared secret, or keep the default 127.0.0.1",
                self.host
            ));
        }
        Ok(())
    }
}

/// 判断 host 是否指向回环地址。
///
/// 覆盖 `localhost`（大小写不敏感）、IPv4 任意 loopback（`127.0.0.0/8`）、
/// IPv6 `::1`（带方括号写法 `[::1]` 也接受）。其它 host 名（如 `0.0.0.0`、
/// 局域网 IP、主机名）都视为非回环。
fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return false;
    }
    // 去掉 IPv6 字面量的方括号（`[::1]` → `::1`）。
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(trimmed);
    if unbracketed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    unbracketed
        .parse::<std::net::IpAddr>()
        .map(|addr| addr.is_loopback())
        .unwrap_or(false)
}

// ── 出站：PeerMailClient ─────────────────────────────────────────────────

/// 出站转发报告（每对端一条结果；不是静默成功）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerForwardReport {
    pub accepted: Vec<String>,
    pub failed: Vec<(String, String)>,
}

impl PeerForwardReport {
    pub fn is_all_failed(&self) -> bool {
        self.accepted.is_empty()
    }
}

/// 出站投递客户端（reqwest 复用总线上的运行时）。
///
/// `peers` 是静态配置（`STAR_AGENT_PEERS`），`discovered` 是**已通过出站闸门**
/// 的发现对端（见 [`filter_discovered_for_forward`]）—— 两者只有在
/// [`Self::all_base_urls`] 里才合并。
pub struct PeerMailClient {
    peers: Vec<String>,
    discovered: Vec<String>,
    shared_key: Option<String>,
    http: reqwest::Client,
}

impl PeerMailClient {
    /// 静态 peers + 已授权的发现对端（环境变量 + 进程级目录）。
    pub fn from_env() -> Self {
        let src = outbound_sources();
        Self::with_sources(
            src.static_peers,
            src.discovered
                .iter()
                .filter_map(|p| p.base_url.clone())
                .collect(),
            src.shared_key,
        )
    }

    pub fn new(peers: Vec<String>, shared_key: Option<String>) -> Self {
        Self::with_sources(peers, Vec::new(), shared_key)
    }

    pub fn with_sources(
        peers: Vec<String>,
        discovered: Vec<String>,
        shared_key: Option<String>,
    ) -> Self {
        Self::with_http_client(peers, discovered, shared_key, reqwest::Client::new())
    }

    /// 测试用：注入**禁用代理**的 http client（回环流量没有理由走系统代理）。
    pub fn with_http_client(
        peers: Vec<String>,
        discovered: Vec<String>,
        shared_key: Option<String>,
        http: reqwest::Client,
    ) -> Self {
        Self {
            peers,
            discovered,
            shared_key,
            http,
        }
    }

    /// 配置的 peers 原始 URL 列表（`/agent-mail` 状态展示用，仅静态）。
    pub fn peer_base_urls(&self) -> Vec<String> {
        self.peers.clone()
    }

    /// 已授权的发现对端 base URL（`/agent-mail discover` 展示用）。
    pub fn discovered_base_urls(&self) -> Vec<String> {
        self.discovered.clone()
    }

    /// 实际可投递的对端（静态在前，去重且保序）。
    pub fn all_base_urls(&self) -> Vec<String> {
        dedup_preserve(
            self.peers
                .iter()
                .chain(self.discovered.iter())
                .cloned()
                .collect(),
        )
    }

    pub fn has_peers(&self) -> bool {
        !self.peers.is_empty() || !self.discovered.is_empty()
    }

    /// 转发一条消息到全部对端（`name@peer` 定向投递请用 [`Self::forward_to`]）。
    pub async fn forward(&self, msg: AgentMessage, _to: &str) -> PeerForwardReport {
        self.forward_to(&msg, &self.all_base_urls()).await
    }

    /// 转发到**指定**对端集合；每个对端一条结果，不可达 / 拒收显式上报。
    pub async fn forward_to(&self, msg: &AgentMessage, targets: &[String]) -> PeerForwardReport {
        let mut accepted = Vec::new();
        let mut failed = Vec::new();
        for peer in targets {
            let url = format!("{}/agent-mail/inbox", peer);
            let mut req = self.http.post(&url).json(msg);
            if let Some(ref key) = self.shared_key {
                req = req.bearer_auth(key);
            }
            match req.send().await {
                Ok(resp) if resp.status() == StatusCode::ACCEPTED => {
                    accepted.push(peer.clone());
                }
                Ok(resp) => failed.push((
                    peer.clone(),
                    format!("peer replied {} (not 202 queued)", resp.status()),
                )),
                Err(e) => failed.push((peer.clone(), format!("unreachable: {}", e))),
            }
        }
        PeerForwardReport { accepted, failed }
    }
}

/// 去重并保持首次出现顺序（静态 peers 优先于发现对端）。
fn dedup_preserve(items: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    items
        .into_iter()
        .filter(|item| seen.insert(item.clone()))
        .collect()
}

// ── 出站路由：name@peer / *all（纯函数，便于单测）────────────────────────

/// 出站路由解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboundRoute {
    /// 发给对端时使用的 `to`（`*all` 归一为 `*`，`name@peer` 去掉 peer 后缀）。
    pub remote_to: String,
    /// 实际投递的对端 base URL（去重保序）。
    pub targets: Vec<String>,
    /// `name@peer` 的 peer 提示没命中任何对端时带回提示，调用方必须显式报错。
    pub unknown_peer: Option<String>,
}

fn url_matches_hint(url: &str, hint_lower: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    if lower.contains(hint_lower) {
        return true;
    }
    // 允许只给主机名（不带端口）。
    if let Some(rest) = lower.split("://").nth(1) {
        let host = rest.split('/').next().unwrap_or(rest);
        if host.split(':').next().unwrap_or(host) == hint_lower {
            return true;
        }
    }
    false
}

/// 解析 `to` 的出站路由。
///
/// - `"*all"` → 本地广播 + 全部对端（`remote_to = "*"`）；
/// - `"name@peer"` → 只投匹配 `peer` 的对端；无匹配则 `unknown_peer = Some(peer)`；
/// - 其它（本地未命中的 `name`）→ 扇出到全部对端。
pub fn resolve_outbound_route(
    to: &str,
    static_peers: &[String],
    discovered: &[DiscoveredPeer],
) -> OutboundRoute {
    let to = to.trim();
    let all_targets = || {
        let mut items: Vec<String> = static_peers.to_vec();
        for peer in discovered {
            if let Some(url) = &peer.base_url {
                items.push(url.clone());
            }
        }
        dedup_preserve(items)
    };

    if to == "*all" {
        return OutboundRoute {
            remote_to: "*".to_string(),
            targets: all_targets(),
            unknown_peer: None,
        };
    }

    if let Some((local, hint)) = to.split_once('@') {
        let hint_lower = hint.trim().to_ascii_lowercase();
        let mut targets: Vec<String> = static_peers
            .iter()
            .filter(|url| url_matches_hint(url, &hint_lower))
            .cloned()
            .collect();
        for peer in discovered {
            if peer.matches_hint(&hint_lower) {
                if let Some(url) = &peer.base_url {
                    targets.push(url.clone());
                }
            }
        }
        let targets = dedup_preserve(targets);
        let unknown_peer = if targets.is_empty() {
            Some(hint.trim().to_string())
        } else {
            None
        };
        let local = local.trim();
        return OutboundRoute {
            remote_to: if local.is_empty() {
                "*".to_string()
            } else {
                local.to_string()
            },
            targets,
            unknown_peer,
        };
    }

    OutboundRoute {
        remote_to: to.to_string(),
        targets: all_targets(),
        unknown_peer: None,
    }
}

/// 出站可用的对端集合（静态 + 已授权发现对端）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OutboundSources {
    pub static_peers: Vec<String>,
    pub discovered: Vec<DiscoveredPeer>,
    pub shared_key: Option<String>,
}

/// 发现对端的出站闸门（纯函数）：
/// - 未 opt-in → 一个都不用：发现只用于「看见」，不允许静默外发内容；
/// - 对端要求 bearer 而本机没有密钥 → 跳过（发了必然 401）。
pub fn filter_discovered_for_forward(
    peers: &[DiscoveredPeer],
    allow: bool,
    have_key: bool,
) -> Vec<DiscoveredPeer> {
    if !allow {
        return Vec::new();
    }
    peers
        .iter()
        .filter(|p| p.base_url.is_some())
        .filter(|p| !(p.requires_bearer() && !have_key))
        .cloned()
        .collect()
}

/// 当前出站可用的对端（读环境 + 进程级发现目录）。
pub fn outbound_sources() -> OutboundSources {
    let shared_key = std::env::var("STAR_AGENT_MAIL_KEY")
        .ok()
        .filter(|k| !k.is_empty());
    let static_peers = active_peers();
    let dcfg = DiscoveryConfig::from_env();
    let discovered = {
        let dir = shared_peer_directory();
        let listed = dir.lock().list();
        filter_discovered_for_forward(&listed, dcfg.forward_to_discovered, shared_key.is_some())
    };
    OutboundSources {
        static_peers,
        discovered,
        shared_key,
    }
}

// ── 进程级装配：listener + discovery（bootstrap 与 UI 共用，幂等）──────────

/// 发现子系统的运行期状态（`/agent-mail status` / `discover` 展示用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryStatus {
    pub instance_id: String,
    pub multicast: bool,
    pub listening: Option<std::net::SocketAddr>,
    pub advertised_base_url: Option<String>,
    pub unicast_targets: Vec<std::net::SocketAddr>,
}

impl From<DiscoveryHandle> for DiscoveryStatus {
    fn from(handle: DiscoveryHandle) -> Self {
        Self {
            instance_id: handle.instance_id,
            multicast: handle.multicast,
            listening: handle.listening,
            advertised_base_url: handle.advertised_base_url,
            unicast_targets: handle.unicast_targets,
        }
    }
}

/// 进程级 mail 装配结果。`started = true` 后重复调用返回同一份状态。
#[derive(Clone, Default)]
pub struct MailSurface {
    pub started: bool,
    pub bound: Option<std::net::SocketAddr>,
    pub wakeup: Option<MailWakeupSignal>,
    pub discovery: Option<DiscoveryStatus>,
}

pub fn shared_mail_surface() -> std::sync::Arc<tokio::sync::Mutex<MailSurface>> {
    static SURFACE: std::sync::OnceLock<std::sync::Arc<tokio::sync::Mutex<MailSurface>>> =
        std::sync::OnceLock::new();
    SURFACE
        .get_or_init(|| std::sync::Arc::new(tokio::sync::Mutex::new(MailSurface::default())))
        .clone()
}

/// 启动 AgentMail 入站 listener 与局域网发现（幂等）。
///
/// 这是**唯一**装配入口：交互路径（`InitAgentMail`）与 headless 路径
/// （`build_runtime_services`）都走它，避免 headless 进程收不到信。
/// 两者默认关闭；任何一步失败只记日志，不影响主流程。
pub async fn start_mail_surface(hub: SharedAgentRouter) -> MailSurface {
    let surface = shared_mail_surface();
    let mut guard = surface.lock().await;
    if guard.started {
        return guard.clone();
    }

    let wakeup = hub.lock().await.wakeup_signal();
    let cfg = MailServerConfig::from_env();

    let mut bound = None;
    if cfg.enabled {
        match spawn_inbound_listener_with_wakeup(
            hub.clone(),
            std::sync::Arc::new(wakeup.clone()),
            cfg.clone(),
        )
        .await
        {
            Ok((addr, _handle)) => {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[AgentMail] inbound listener ready on {}",
                    addr
                ));
                bound = Some(addr);
            }
            Err(reason) => {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[AgentMail] listener not started: {}",
                    reason
                ));
            }
        }
    }

    let dcfg = DiscoveryConfig::from_env();
    let mut discovery = None;
    if dcfg.enabled {
        // 只在 listener 真的对外可达时才声明 base_url：绑回环的 listener
        // 对远端不可达，声明了只会让对端投递失败。
        let exposes_lan = !is_loopback_host(&cfg.host);
        let inbox_port = if exposes_lan {
            bound.map(|addr| addr.port())
        } else {
            None
        };
        if bound.is_some() && !exposes_lan {
            crate::utils::logging::append_debug_log_line(
                "[DISCOVERY] listener is loopback-only; peers can see this instance but cannot deliver to it \
                 (set STAR_AGENT_MAIL_HOST + STAR_AGENT_MAIL_KEY to expose)",
            );
        }
        match spawn_discovery(dcfg, hub.clone(), inbox_port, cfg.shared_key.is_some()).await {
            Ok(handle) => {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[DISCOVERY] active (multicast={}, listening={:?})",
                    handle.multicast, handle.listening
                ));
                discovery = Some(DiscoveryStatus::from(handle));
            }
            Err(reason) => {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[DISCOVERY] not started: {}",
                    reason
                ));
            }
        }
    }

    guard.started = true;
    guard.bound = bound;
    guard.wakeup = Some(wakeup);
    guard.discovery = discovery;
    guard.clone()
}

// ── 发现（Phase 5.3 后半）：well-known 卡片探测 ──────────────────────────

/// 一个对端的发现结果（卡片字段 + 探测状态）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerCard {
    /// 探针请求用的 base URL。
    pub base_url: String,
    /// 探测结果：Ok = 对端是 starcode agent-mail 服务。
    pub status: Result<(), String>,
    /// 卡片内容（探测成功时有）。
    pub kind: Option<String>,
    pub version: Option<i64>,
    pub inbox_path: Option<String>,
    /// 卡片宣称的鉴权方式（`bearer` / `none-loopback`）。
    pub auth: Option<String>,
}

/// 逐对端探测 `GET /.well-known/star-agent.json`。
///
/// 这是 semiautomatic 发现的内核：`STAR_AGENT_PEERS` 给候选列表，探测卡片
/// 确认对端真是 agent-mail 服务并读它的鉴权策略。**不做 mDNS 自动扫描**
/// （设计 §7.2 第 2 条：v1 保持可审计）——列表外的地址永远不会被主动探测。
pub async fn discover_peers(peers: &[String]) -> Vec<PeerCard> {
    let http = reqwest::Client::new();
    let mut cards = Vec::new();
    for peer in peers {
        let url = format!("{}/.well-known/star-agent.json", peer);
        match http
            .get(&url)
            .timeout(std::time::Duration::from_secs(3))
            .send()
            .await
        {
            Ok(resp) if resp.status() == StatusCode::OK => {
                match resp.json::<serde_json::Value>().await {
                    Ok(card)
                        if card.get("kind").and_then(|k| k.as_str())
                            == Some("starcode-agent-mail") =>
                    {
                        cards.push(PeerCard {
                            base_url: peer.clone(),
                            status: Ok(()),
                            kind: card.get("kind").and_then(|k| k.as_str()).map(String::from),
                            version: card.get("version").and_then(|v| v.as_i64()),
                            inbox_path: card
                                .get("inbox_path")
                                .and_then(|p| p.as_str())
                                .map(String::from),
                            auth: card.get("auth").and_then(|a| a.as_str()).map(String::from),
                        });
                    }
                    Ok(_) => cards.push(PeerCard {
                        base_url: peer.clone(),
                        status: Err("not an agent-mail service (unknown card)".into()),
                        kind: None,
                        version: None,
                        inbox_path: None,
                        auth: None,
                    }),
                    Err(e) => cards.push(PeerCard {
                        base_url: peer.clone(),
                        status: Err(format!("card decode failed: {}", e)),
                        kind: None,
                        version: None,
                        inbox_path: None,
                        auth: None,
                    }),
                }
            }
            Ok(resp) => cards.push(PeerCard {
                base_url: peer.clone(),
                status: Err(format!("probe replied {}", resp.status())),
                kind: None,
                version: None,
                inbox_path: None,
                auth: None,
            }),
            Err(e) => cards.push(PeerCard {
                base_url: peer.clone(),
                status: Err(format!("unreachable: {}", e)),
                kind: None,
                version: None,
                inbox_path: None,
                auth: None,
            }),
        }
    }
    cards
}

// ── 入站：HTTP listener ──────────────────────────────────────────────────

/// 启动入站邮箱 listener。返回 `(bound_addr, JoinHandle)` 便于测试断言与
/// bootstrap 记日志。配置禁用 / 不安全时返回错误说明，不启动。
pub async fn spawn_inbound_listener(
    hub: SharedAgentRouter,
    cfg: MailServerConfig,
) -> Result<(std::net::SocketAddr, tokio::task::JoinHandle<()>), String> {
    spawn_inbound_listener_impl(hub, None, cfg).await
}

/// 同 [`spawn_inbound_listener`]，但携带到信唤醒信号（IdleNotification 联动，
/// Phase 6）：远端来信落进本地 mailbox 后顺手 notify，UI 空闲等待被唤醒后
/// 注入一条 user 消息让 agent 立刻消费（而不是干等下一次用户输入）。
pub async fn spawn_inbound_listener_with_wakeup(
    hub: SharedAgentRouter,
    wakeup: std::sync::Arc<super::MailWakeupSignal>,
    cfg: MailServerConfig,
) -> Result<(std::net::SocketAddr, tokio::task::JoinHandle<()>), String> {
    spawn_inbound_listener_impl(hub, Some(wakeup), cfg).await
}

async fn spawn_inbound_listener_impl(
    hub: SharedAgentRouter,
    wakeup: Option<std::sync::Arc<super::MailWakeupSignal>>,
    cfg: MailServerConfig,
) -> Result<(std::net::SocketAddr, tokio::task::JoinHandle<()>), String> {
    if !cfg.enabled {
        return Err("mail listener disabled (STAR_AGENT_MAIL_ENABLED unset)".into());
    }
    cfg.is_safe_to_start()?;

    let addr = format!("{}:{}", cfg.host, cfg.port);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|e| format!("bind {}: {}", addr, e))?;
    let bound: std::net::SocketAddr = listener.local_addr().map_err(|e| e.to_string())?;

    let key_for_auth = cfg.shared_key.clone();
    let wakeup_for_conn = wakeup.clone();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((stream, _peer)) = listener.accept().await else {
                break;
            };
            let io = hyper_util::rt::TokioIo::new(stream);
            let hub = hub.clone();
            let shared_key = key_for_auth.clone();
            let wakeup_sig = wakeup_for_conn.clone();
            // hyper/http-body-util 都是依赖树里的既有版本（reqwest 传递依赖）。
            tokio::spawn(async move {
                let service =
                    hyper::service::service_fn(move |req: Request<hyper::body::Incoming>| {
                        let hub = hub.clone();
                        let shared_key = shared_key.clone();
                        let wakeup_sig = wakeup_sig.clone();
                        async move { handle_mail_request(hub, wakeup_sig, shared_key, req).await }
                    });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, service)
                    .await;
            });
        }
    });

    Ok((bound, handle))
}

/// 单个 HTTP 请求的处理：仅 `GET /.well-known/star-agent.json` 与
/// `POST /agent-mail/inbox` 两个路由，其余 404。
async fn handle_mail_request(
    hub: SharedAgentRouter,
    wakeup: Option<std::sync::Arc<super::MailWakeupSignal>>,
    shared_key: Option<String>,
    req: Request<hyper::body::Incoming>,
) -> Result<Response<http_body_util::Full<Bytes>>, std::convert::Infallible> {
    use http_body_util::Full;
    let response = match (req.method(), req.uri().path()) {
        (&hyper::Method::GET, "/.well-known/star-agent.json") => {
            let card = serde_json::json!({
                "kind": "starcode-agent-mail",
                "version": 1,
                // 收件地址要拿请求的 Host 头拼 —— 卡片里不带本机配好的 host，
                // 否则反过来发现的同学拿到一个绑定 0.0.0.0 的假地址。
                "inbox_path": "/agent-mail/inbox",
                "auth": if shared_key.is_some() { "bearer" } else { "none-loopback" },
            });
            Response::new(Full::new(
                serde_json::to_vec(&card).unwrap_or_default().into(),
            ))
        }
        (&hyper::Method::POST, "/agent-mail/inbox") => {
            // 鉴权：密钥已配置时强制 Bearer；未配置只允许回环部署（见
            // is_safe_to_start 的启动闸门），这里不再重复判断来源 IP。
            if let Some(ref key) = shared_key {
                let ok = req
                    .headers()
                    .get(hyper::header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .map(|v| v.trim_start_matches("Bearer ").trim_end() == key.as_str())
                    .unwrap_or(false);
                if !ok {
                    return Ok(json_response(
                        StatusCode::UNAUTHORIZED,
                        r#"{"error":"unauthorized"}"#,
                    ));
                }
            }

            let body = match req.into_body().collect().await {
                Ok(c) => c.to_bytes(),
                Err(_) => {
                    return Ok(json_response(
                        StatusCode::BAD_REQUEST,
                        r#"{"error":"body_read_failed"}"#,
                    ))
                }
            };
            if body.len() > MAX_BODY_BYTES {
                return Ok(json_response(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    r#"{"error":"message_too_large"}"#,
                ));
            }

            let msg: AgentMessage = match serde_json::from_slice(&body) {
                Ok(m) => m,
                Err(_) => {
                    return Ok(json_response(
                        StatusCode::BAD_REQUEST,
                        r#"{"error":"invalid_message"}"#,
                    ))
                }
            };

            // 无死信：投本地 hub。目标未注册 → 404 显式拒绝（发送方按失败上报）。
            let mut router = hub.lock().await;
            // 跨机广播 `*all` 在本机等价于本地广播 `*`（§7.2 第 3 条）。
            let to = if msg.to.trim() == "*all" {
                "*".to_string()
            } else {
                msg.to.clone()
            };
            // 出站转发的发送者记作其原 from（广播排除自身用的是本地视角，
            // 远端来信的 from_identity 只影响 "*" 广播，这里单条投递不受影响）。
            let delivery = router.deliver(msg, &to, "remote");
            // 到信唤醒（Phase 6）：投给 lead / 广播时通知空闲等待方。
            if let Some(ref sig) = wakeup {
                let wake = match &delivery {
                    super::Delivery::Delivered { mailbox_key, .. } => {
                        mailbox_key == super::LEAD_IDENTITY
                    }
                    super::Delivery::Broadcast { .. } => true,
                    super::Delivery::UnknownTarget { .. } | super::Delivery::Rejected { .. } => {
                        false
                    }
                };
                if wake {
                    sig.notify_mail();
                }
            }
            match delivery {
                super::Delivery::Delivered { mailbox_key, .. } => {
                    let body = serde_json::json!({"status":"queued","mailbox":mailbox_key});
                    json_response(
                        StatusCode::ACCEPTED,
                        &serde_json::to_string(&body).unwrap_or_default(),
                    )
                }
                super::Delivery::Broadcast { delivered_to } => {
                    let body = serde_json::json!({"status":"queued","delivered_to":delivered_to});
                    json_response(
                        StatusCode::ACCEPTED,
                        &serde_json::to_string(&body).unwrap_or_default(),
                    )
                }
                super::Delivery::Rejected { to, reason } => {
                    let body =
                        serde_json::json!({"error":"delivery_rejected","to":to,"reason":reason});
                    json_response(
                        StatusCode::CONFLICT,
                        &serde_json::to_string(&body).unwrap_or_default(),
                    )
                }
                super::Delivery::UnknownTarget { to } => {
                    let body = serde_json::json!({"error":"unknown_target","to":to});
                    json_response(
                        StatusCode::NOT_FOUND,
                        &serde_json::to_string(&body).unwrap_or_default(),
                    )
                }
            }
        }
        _ => Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Full::new(Bytes::from_static(b"{\"error\":\"not_found\"}")))
            .unwrap(),
    };
    Ok(response)
}

fn json_response(status: StatusCode, body: &str) -> Response<http_body_util::Full<Bytes>> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(http_body_util::Full::new(body.as_bytes().to_vec().into()))
        .unwrap()
}

// ── 出站 fallback：LocalMissForwarder ────────────────────────────────────
// runner.deliver_message 在本地 UnknownTarget 且配置了 peers 时调 forward。

/// 环境快照（测试用：可注入 peers/key 而不必动进程环境）。
pub fn active_peers() -> Vec<String> {
    std::env::var("STAR_AGENT_PEERS")
        .map(|v| {
            v.split(',')
                .map(|p| p.trim().trim_end_matches('/').to_string())
                .filter(|p| !p.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::messaging::new_shared_router;

    fn cfg(host: &str, port: u16, key: Option<&str>, enabled: bool) -> MailServerConfig {
        MailServerConfig {
            host: host.into(),
            port,
            shared_key: key.map(String::from),
            enabled,
        }
    }

    /// 测试专用 client：**禁用系统代理**。
    ///
    /// 这些测试打的是本机回环 listener。用户壳里常设 `http_proxy`
    /// 且 `no_proxy` 用 `127.*` 这类 reqwest 不识别的通配写法 —— 请求会
    /// 被偶发送进代理，回 502，把断言 401/404/202 的测试变成 flake
    /// （现场：全量跑挂、单跑过）。回环流量没有理由走代理。
    fn loopback_http() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build no-proxy client")
    }

    #[test]
    fn mail_server_config_defaults_and_safety_gate() {
        // 默认回环无密钥 → 可以启动（回环免配置语义）
        assert!(cfg("127.0.0.1", 7901, None, true)
            .is_safe_to_start()
            .is_ok());
        // 非回环无密钥 → 拒绝启动（§7.2 安全闸门）
        let err = cfg("0.0.0.0", 7901, None, true).is_safe_to_start();
        assert!(err.is_err());
        // 非回环 + 密钥 → 放行
        assert!(cfg("0.0.0.0", 7901, Some("k"), true)
            .is_safe_to_start()
            .is_ok());
        // 未启用 → 不启动
        assert!(!cfg("127.0.0.1", 7901, None, false).enabled);
    }

    /// 回环判断不能只认 `127.0.0.1` / 小写 `localhost`：`::1`、`[::1]`、
    /// 大写 `LOCALHOST` 和其它 loopback IPv4 都是本机绑定。
    #[test]
    fn loopback_hosts_are_recognized_for_safety_gate() {
        for host in [
            "127.0.0.1",
            "127.0.0.2",
            "localhost",
            "LOCALHOST",
            "LocalHost",
            "::1",
            "[::1]",
        ] {
            assert!(
                cfg(host, 7901, None, true).is_safe_to_start().is_ok(),
                "{host} is loopback and must start without a shared key"
            );
            assert!(is_loopback_host(host), "{host} should be loopback");
        }
        for host in ["0.0.0.0", "192.168.1.10", "example.com", "::", ""] {
            assert!(
                cfg(host, 7901, None, true).is_safe_to_start().is_err(),
                "{host} exposes the listener and must require a key"
            );
            assert!(!is_loopback_host(host), "{host} should not be loopback");
        }
    }

    #[tokio::test]
    async fn inbound_delivers_to_local_mailbox_and_rejects_unknown() {
        let hub = new_shared_router();
        let mut router = hub.lock().await;
        router.register_entry("researcher", "agent-aaa111", Some("researcher".into()));
        drop(router);

        // 挑随机端口避免并行测试冲突：bind :0 然后用 bound addr（简化为
        // 直接用 spawn 返回的 bound）。
        let (bound, handle) = spawn_inbound_listener(hub.clone(), cfg("127.0.0.1", 0, None, true))
            .await
            .expect("listener should start on loopback");
        let url = format!("http://{}/agent-mail/inbox", bound);

        let http = loopback_http();

        // 未知目标 → 404 unknown_target（无死信语义）
        let mut ghost = AgentMessage::new("lead", "谁来收？", "投递");
        ghost.to = "ghost".into();
        let resp = http.post(&url).json(&ghost).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["error"], "unknown_target");

        // 已注册目标 → 202 queued + 落进本地 mailbox
        let mut ok = AgentMessage::new("lead", "跨进程你好", "握手");
        ok.to = "researcher".into();
        let resp = http.post(&url).json(&ok).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["status"], "queued");
        assert_eq!(
            hub.lock().await.drain("researcher")[0].content,
            "跨进程你好"
        );

        // well-known 发现卡片
        let resp = http
            .get(format!("http://{}/.well-known/star-agent.json", bound))
            .send()
            .await
            .unwrap();
        let card: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(card["kind"], "starcode-agent-mail");
        assert_eq!(card["version"], 1);

        handle.abort();
        let _ = bound;
    }

    #[tokio::test]
    async fn inbound_requires_bearer_when_key_configured() {
        let hub = new_shared_router();
        let (bound, handle) =
            spawn_inbound_listener(hub, cfg("127.0.0.1", 0, Some("sekret"), true))
                .await
                .unwrap();
        let url = format!("http://{}/agent-mail/inbox", bound);
        let http = loopback_http();

        let mut msg = AgentMessage::new("lead", "x", "s");
        msg.to = "someone".into();

        // 无头 / 错密钥 → 401
        let resp = http.post(&url).json(&msg).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let resp = http
            .post(&url)
            .bearer_auth("wrong")
            .json(&msg)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // 对密钥 → 202（目标未注册也会 404，但鉴权先过；这里只验 401 之门）
        let resp = http
            .post(&url)
            .bearer_auth("sekret")
            .json(&msg)
            .send()
            .await
            .unwrap();
        assert_ne!(resp.status(), StatusCode::UNAUTHORIZED);

        handle.abort();
    }

    /// E2E：两个 hub + 两个 listener = 两个 StarCode 进程。
    /// 进程 A 本地对 "researcher" 无注册 → PeerMailClient 转发 → 进程 B 的
    /// researcher mailbox 落箱 → drain 消费。这是设计文档 §7.2 的全链路。
    #[tokio::test]
    async fn two_process_cross_forward_lands_in_peer_mailbox() {
        // 进程 A：只有 lead，没有 researcher
        let hub_a = new_shared_router();
        hub_a.lock().await.register_entry(
            crate::agent::messaging::LEAD_IDENTITY,
            "lead-a",
            Some(crate::agent::messaging::LEAD_IDENTITY.into()),
        );
        let (_bound_a, handle_a) =
            spawn_inbound_listener(hub_a.clone(), cfg("127.0.0.1", 0, None, true))
                .await
                .unwrap();

        // 进程 B：注册了 researcher
        let hub_b = new_shared_router();
        hub_b
            .lock()
            .await
            .register_entry("researcher", "agent-b222", Some("researcher".into()));
        let (bound_b, handle_b) =
            spawn_inbound_listener(hub_b.clone(), cfg("127.0.0.1", 0, None, true))
                .await
                .unwrap();

        // A 的出站 client 指向 B 的入站地址（真实 HTTP 往返）
        let client = PeerMailClient::new(vec![format!("http://{}", bound_b)], None);
        let mut msg = AgentMessage::new(
            crate::agent::messaging::LEAD_IDENTITY,
            "B 上的 researcher 请查收",
            "跨进程派活",
        );
        msg.to = "researcher".into();
        let report = client.forward(msg, "researcher").await;

        // 对账：accepted = 传给 client 的 peer URL（含 scheme），无失败
        assert_eq!(report.accepted, vec![format!("http://{}", bound_b)]);
        assert!(report.failed.is_empty());

        // B 的 mailbox 真的收到了（from 保留 A 的 lead 身份）
        let drained = hub_b.lock().await.drain("researcher");
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].from, crate::agent::messaging::LEAD_IDENTITY);
        assert_eq!(drained[0].to, "researcher");
        assert!(drained[0].content.contains("B 上的 researcher"));

        // A 本地邮箱无残留（没投进 A）
        assert_eq!(hub_a.lock().await.pending_count("researcher"), 0);

        handle_a.abort();
        handle_b.abort();
    }

    #[test]
    fn peer_report_flags_total_failure() {
        let empty = PeerForwardReport {
            accepted: vec![],
            failed: vec![("p1".into(), "unreachable".into())],
        };
        assert!(empty.is_all_failed());
        let some = PeerForwardReport {
            accepted: vec!["p2".into()],
            failed: vec![],
        };
        assert!(!some.is_all_failed());
    }

    #[tokio::test]
    async fn forwarder_reports_unreachable_peers_explicitly() {
        // 指向一个没人监听的端口 → failed 显式上报（无死信）
        let client = PeerMailClient::new(vec!["http://127.0.0.1:1".into()], None);
        let msg = AgentMessage::new("lead", "no one home", "测试");
        let report = client.forward(msg, "researcher").await;
        assert!(report.is_all_failed());
        assert_eq!(report.failed.len(), 1);
    }

    fn discovered_peer(
        instance_id: &str,
        name: &str,
        base_url: Option<&str>,
        auth: &str,
    ) -> DiscoveredPeer {
        DiscoveredPeer {
            instance_id: instance_id.into(),
            name: name.into(),
            base_url: base_url.map(String::from),
            auth: auth.into(),
            agents: vec!["researcher".into()],
            capabilities: vec!["agent-mail".into()],
            source: "10.0.0.7:9530".parse().expect("source addr"),
            last_seen: 1,
        }
    }

    #[test]
    fn route_all_broadcast_normalizes_to_star_and_uses_every_peer() {
        let route = resolve_outbound_route(
            "*all",
            &["http://10.0.0.5:7901".to_string()],
            &[discovered_peer(
                "abc",
                "host-b",
                Some("http://10.0.0.7:7901"),
                "none",
            )],
        );
        assert_eq!(route.remote_to, "*", "*all 必须归一为本地广播语义");
        assert_eq!(
            route.targets,
            vec![
                "http://10.0.0.5:7901".to_string(),
                "http://10.0.0.7:7901".to_string()
            ]
        );
        assert!(route.unknown_peer.is_none());
    }

    #[test]
    fn route_peer_hint_targets_only_matching_peers() {
        let static_peers = vec![
            "http://10.0.0.5:7901".to_string(),
            "http://10.0.0.6:7901".to_string(),
        ];
        let discovered = vec![
            discovered_peer("abc", "host-b", Some("http://10.0.0.7:7901"), "none"),
            discovered_peer("def", "host-c", Some("http://10.0.0.8:7901"), "none"),
        ];

        // 按实例名定向：只命中 host-c
        let route = resolve_outbound_route("researcher@host-c", &static_peers, &discovered);
        assert_eq!(route.remote_to, "researcher");
        assert_eq!(route.targets, vec!["http://10.0.0.8:7901".to_string()]);
        assert!(route.unknown_peer.is_none());

        // 按 IP 定向：命中静态 peer
        let route = resolve_outbound_route("researcher@10.0.0.5", &static_peers, &discovered);
        assert_eq!(route.targets, vec!["http://10.0.0.5:7901".to_string()]);
        assert_eq!(route.remote_to, "researcher");
    }

    #[test]
    fn route_unknown_peer_hint_is_reported_not_broadcast() {
        let route = resolve_outbound_route(
            "researcher@nowhere",
            &["http://10.0.0.5:7901".to_string()],
            &[discovered_peer(
                "abc",
                "host-b",
                Some("http://10.0.0.7:7901"),
                "none",
            )],
        );
        assert_eq!(route.unknown_peer.as_deref(), Some("nowhere"));
        assert!(
            route.targets.is_empty(),
            "未知 peer 绝不能退化成群发（否则消息泄露到非预期机器）"
        );
        assert_eq!(route.remote_to, "researcher");
    }

    #[test]
    fn route_plain_name_fans_out_to_all_peers() {
        let route = resolve_outbound_route(
            "researcher",
            &["http://10.0.0.5:7901".to_string()],
            &[discovered_peer(
                "abc",
                "host-b",
                Some("http://10.0.0.7:7901"),
                "none",
            )],
        );
        assert_eq!(route.remote_to, "researcher");
        assert_eq!(route.targets.len(), 2);
        assert!(route.unknown_peer.is_none());
    }

    #[test]
    fn route_bare_at_peer_broadcasts_to_that_peer_only() {
        let route = resolve_outbound_route(
            "@host-b",
            &[],
            &[discovered_peer(
                "abc",
                "host-b",
                Some("http://10.0.0.7:7901"),
                "none",
            )],
        );
        assert_eq!(route.remote_to, "*");
        assert_eq!(route.targets, vec!["http://10.0.0.7:7901".to_string()]);
    }

    #[test]
    fn discovered_forward_gate_requires_opt_in_and_key() {
        let peers = vec![
            discovered_peer("a", "host-a", Some("http://10.0.0.7:7901"), "none"),
            discovered_peer("b", "host-b", Some("http://10.0.0.8:7901"), "bearer"),
            discovered_peer("c", "host-c", None, "none"),
        ];
        // 未 opt-in：一个都不用（发现只用于「看见」）。
        assert!(filter_discovered_for_forward(&peers, false, true).is_empty());
        // opt-in + 有密钥：要求 bearer 的对端也放行；无 base_url 的跳过。
        let allowed = filter_discovered_for_forward(&peers, true, true);
        assert_eq!(allowed.len(), 2);
        // opt-in 但无密钥：跳过 bearer 对端（发了必然 401）。
        let allowed = filter_discovered_for_forward(&peers, true, false);
        assert_eq!(allowed.len(), 1);
        assert_eq!(allowed[0].name, "host-a");
    }

    #[test]
    fn client_merges_static_and_discovered_targets_without_duplicates() {
        let client = PeerMailClient::with_sources(
            vec!["http://a:1".into()],
            vec!["http://b:2".into()],
            None,
        );
        assert_eq!(client.peer_base_urls(), vec!["http://a:1".to_string()]);
        assert_eq!(
            client.discovered_base_urls(),
            vec!["http://b:2".to_string()]
        );
        assert_eq!(
            client.all_base_urls(),
            vec!["http://a:1".to_string(), "http://b:2".to_string()]
        );
        assert!(client.has_peers());

        let dup = PeerMailClient::with_sources(
            vec!["http://a:1".into()],
            vec!["http://a:1".into()],
            None,
        );
        assert_eq!(dup.all_base_urls().len(), 1, "同一对端只投一次");
    }

    #[tokio::test]
    async fn inbound_all_broadcast_lands_in_every_local_mailbox() {
        let hub = new_shared_router();
        {
            let mut router = hub.lock().await;
            router.register_entry("researcher", "agent-a", Some("researcher".into()));
            router.register_entry("coder", "agent-b", Some("coder".into()));
        }
        let (bound, handle) = spawn_inbound_listener(hub.clone(), cfg("127.0.0.1", 0, None, true))
            .await
            .expect("listener should start");
        let http = loopback_http();

        let mut msg = AgentMessage::new("lead", "全体注意", "跨机广播");
        msg.to = "*all".into();
        let resp = http
            .post(format!("http://{}/agent-mail/inbox", bound))
            .json(&msg)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["status"], "queued");

        let mut router = hub.lock().await;
        assert_eq!(router.drain("researcher").len(), 1);
        assert_eq!(router.drain("coder").len(), 1);
        drop(router);
        handle.abort();
    }

    #[tokio::test]
    async fn forward_to_only_hits_the_named_peer() {
        // 两个 listener 模拟两台机器；`name@peer` 定向只应命中其中一个。
        let hub_a = new_shared_router();
        hub_a
            .lock()
            .await
            .register_entry("researcher", "agent-a", Some("researcher".into()));
        let (_bound_a, handle_a) =
            spawn_inbound_listener(hub_a.clone(), cfg("127.0.0.1", 0, None, true))
                .await
                .unwrap();

        let hub_b = new_shared_router();
        hub_b
            .lock()
            .await
            .register_entry("researcher", "agent-b", Some("researcher".into()));
        let (bound_b, handle_b) =
            spawn_inbound_listener(hub_b.clone(), cfg("127.0.0.1", 0, None, true))
                .await
                .unwrap();

        let client = PeerMailClient::with_http_client(vec![], vec![], None, loopback_http());
        let mut msg = AgentMessage::new("lead", "只给 B", "定向");
        msg.to = "researcher".into();
        let target = format!("http://{}", bound_b);
        let report = client.forward_to(&msg, std::slice::from_ref(&target)).await;
        assert_eq!(report.accepted, vec![target]);
        assert!(report.failed.is_empty());

        assert_eq!(hub_b.lock().await.drain("researcher").len(), 1);
        assert_eq!(
            hub_a.lock().await.pending_count("researcher"),
            0,
            "未被选中的对端不能收到"
        );

        handle_a.abort();
        handle_b.abort();
    }

    #[tokio::test]
    async fn mail_surface_start_is_idempotent() {
        let hub = new_shared_router();
        let first = start_mail_surface(hub.clone()).await;
        let second = start_mail_surface(hub.clone()).await;
        assert!(first.started && second.started);
        assert_eq!(first.bound, second.bound);
        assert_eq!(first.discovery, second.discovery);
        // 唤醒信号必须来自 hub（不能另建一个没有投递者的信号）。
        assert!(first.wakeup.is_some());
    }
}
