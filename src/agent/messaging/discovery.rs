//! 局域网自动发现（UDP 组播信标 + 单播兜底）。
//!
//! 设计依据：`docs/agent-messaging-design.zh-CN.md` §7.2 第 2 条（补齐自动发现）。
//!
//! 行为：
//! - 周期性向组播组发一条 [`Beacon`]（`multicast_ttl = 1`，只在本局域网内传播）；
//! - 同时监听该组，收到的信标写入进程级 [`PeerDirectory`]；
//! - 收到**陌生**实例时立刻回发一次信标，缩短互相发现的时间；
//! - 组播不可用（容器 / 无 multicast 路由）时降级为只发单播目标
//!   （`STAR_AGENT_DISCOVERY_UNICAST`），并把 `multicast = false` 报给 `/agent-mail status`。
//!
//! 安全边界（重要）：
//! - **信标完全不可信**：任何人都能伪造它，因此它只用于「看见」对端，
//!   不参与鉴权；投递仍由 [`super::remote`] 的 Bearer 共享密钥 + 入站闸门负责。
//! - 向「发现到的对端」转发内容必须显式 opt-in（`STAR_AGENT_DISCOVERY_FORWARD=1`），
//!   否则出站只走静态 `STAR_AGENT_PEERS`。
//! - 信标体积、字段长度、目标数量全部有上限，避免被超大包打爆。

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::UdpSocket;
use tokio::sync::Notify;

use super::SharedAgentRouter;

/// 信标协议魔数：非本协议的数据报直接丢弃。
pub const BEACON_KIND: &str = "starcode-agent-mail";
/// 当前信标版本；收到更高版本时忽略（向前兼容由显式升级保证）。
pub const BEACON_VERSION: i64 = 1;
/// 默认发现端口。**组播组没有默认值** —— 组地址属于网络环境的一部分，
/// 必须由部署方用 `STAR_AGENT_DISCOVERY_ADDR` 显式给出（见 [`DiscoveryConfig`]）。
pub const DEFAULT_PORT: u16 = 9530;
/// 单条信标上限：留足 MTU 余量，避免 IP 分片。
pub const MAX_BEACON_BYTES: usize = 1400;
/// 默认组播 TTL：`1` = 只在本子网内传播（不向局域网外泄露）。
pub const DEFAULT_TTL: u32 = 1;
/// 信标里最多携带多少个可寻址目标（够路由用即可）。
pub const MAX_ROSTER_ENTRIES: usize = 24;
/// 单个字符串字段上限。
const MAX_FIELD_CHARS: usize = 64;

fn env_flag(name: &str, default: bool) -> bool {
    match std::env::var(name) {
        Ok(raw) => {
            let v = raw.trim().to_ascii_lowercase();
            !(v.is_empty() || v == "0" || v == "false" || v == "off" || v == "no")
        }
        Err(_) => default,
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn clamp_field(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.chars().count() <= MAX_FIELD_CHARS {
        trimmed.to_string()
    } else {
        trimmed.chars().take(MAX_FIELD_CHARS).collect()
    }
}

/// 发现配置。默认**关闭**（`STAR_AGENT_DISCOVERY` 未设置）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryConfig {
    pub enabled: bool,
    /// 组播组地址；**无默认值**，必须由 `STAR_AGENT_DISCOVERY_ADDR` 给出。
    /// `None` → 不做组播，只走 `unicast_targets`。
    pub group: Option<Ipv4Addr>,
    pub port: u16,
    pub interval_secs: u64,
    /// 绑定的网卡地址；`None` 表示**自动枚举全部可用网卡**（推荐）。
    pub iface: Option<Ipv4Addr>,
    /// 组播 TTL：`1` = 只在本子网（默认，不向局域网外泄露）；跨网段需上调。
    pub ttl: u32,
    /// 单播兜底目标（组播被交换机/容器吃掉时仍能互相发现）。
    pub unicast_targets: Vec<SocketAddr>,
    /// 本实例在信标里对外声明的名字（`name@peer` 路由用）。
    pub instance_name: String,
    /// 是否允许把消息转发到「发现到的」对端（默认 false，必须显式打开）。
    pub forward_to_discovered: bool,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            group: None,
            port: DEFAULT_PORT,
            interval_secs: 15,
            iface: None,
            ttl: DEFAULT_TTL,
            unicast_targets: Vec::new(),
            instance_name: default_instance_name(),
            forward_to_discovered: false,
        }
    }
}

fn default_instance_name() -> String {
    for key in ["STAR_AGENT_MAIL_NAME", "HOSTNAME", "COMPUTERNAME"] {
        if let Ok(value) = std::env::var(key) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return clamp_field(trimmed);
            }
        }
    }
    "starcode".to_string()
}

impl DiscoveryConfig {
    /// 从环境变量读取配置。
    ///
    /// - `STAR_AGENT_DISCOVERY`：总开关（`1/true/on` 打开）
    /// - `STAR_AGENT_DISCOVERY_FORWARD`：允许向发现到的对端转发（opt-in）
    /// - `STAR_AGENT_DISCOVERY_ADDR`：组播组 `group:port` 或 `group`（**无默认值**，
    ///   组地址属于网络环境，必须由部署方给出；未设则只走单播目标）
    /// - `STAR_AGENT_DISCOVERY_INTERVAL`：信标间隔秒数（2..=300）
    /// - `STAR_AGENT_DISCOVERY_IFACE`：只在这块网卡上收发（默认自动枚举全部）
    /// - `STAR_AGENT_DISCOVERY_TTL`：组播 TTL（1..=16，默认 1 = 仅本子网）
    /// - `STAR_AGENT_DISCOVERY_UNICAST`：逗号分隔的单播目标
    /// - `STAR_AGENT_MAIL_NAME`：本实例名字
    pub fn from_env() -> Self {
        let mut cfg = Self::default();
        cfg.enabled = env_flag("STAR_AGENT_DISCOVERY", false);
        cfg.forward_to_discovered = env_flag("STAR_AGENT_DISCOVERY_FORWARD", false);

        if let Ok(raw) = std::env::var("STAR_AGENT_DISCOVERY_ADDR") {
            let raw = raw.trim();
            if let Some((group, port)) = raw.rsplit_once(':') {
                if let (Ok(group), Ok(port)) = (group.parse::<Ipv4Addr>(), port.parse::<u16>()) {
                    cfg.group = Some(group);
                    cfg.port = port;
                }
            } else if let Ok(group) = raw.parse::<Ipv4Addr>() {
                cfg.group = Some(group);
            }
        }

        if let Ok(raw) = std::env::var("STAR_AGENT_DISCOVERY_INTERVAL") {
            if let Ok(secs) = raw.trim().parse::<u64>() {
                cfg.interval_secs = secs.clamp(2, 300);
            }
        }

        if let Ok(raw) = std::env::var("STAR_AGENT_DISCOVERY_IFACE") {
            if let Ok(ip) = raw.trim().parse::<Ipv4Addr>() {
                cfg.iface = Some(ip);
            }
        }

        if let Ok(raw) = std::env::var("STAR_AGENT_DISCOVERY_TTL") {
            if let Ok(ttl) = raw.trim().parse::<u32>() {
                cfg.ttl = ttl.clamp(1, 16);
            }
        }

        if let Ok(raw) = std::env::var("STAR_AGENT_DISCOVERY_UNICAST") {
            cfg.unicast_targets = raw
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .filter_map(|item| item.parse::<SocketAddr>().ok())
                .collect();
        }

        if let Ok(raw) = std::env::var("STAR_AGENT_MAIL_NAME") {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                cfg.instance_name = clamp_field(trimmed);
            }
        }

        cfg
    }

    /// 目录里对端的过期时间：3 个信标周期，最少 30 秒。
    pub fn ttl_secs(&self) -> u64 {
        self.interval_secs.saturating_mul(3).max(30)
    }
}

/// 一条发现信标。字段全部是「声明」，消费方必须按不可信处理。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Beacon {
    pub kind: String,
    pub version: i64,
    pub instance_id: String,
    pub name: String,
    /// 对端可达的 base URL；listener 只绑回环时为 `None`（远端够不着）。
    #[serde(default)]
    pub base_url: Option<String>,
    /// 入站鉴权方式：`bearer` / `none`。
    #[serde(default)]
    pub auth: String,
    /// 本实例可被寻址的目标名册（身份键 + 别名）。
    #[serde(default)]
    pub agents: Vec<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    pub ts: u64,
}

impl Beacon {
    /// 编码为 JSON 字节；超过 [`MAX_BEACON_BYTES`] 时返回 `None`。
    pub fn encode(&self) -> Option<Vec<u8>> {
        let bytes = serde_json::to_vec(self).ok()?;
        (bytes.len() <= MAX_BEACON_BYTES).then_some(bytes)
    }

    /// 编码；若超限则逐步裁剪名册直到装得下（保底返回空名册版本）。
    pub fn encode_fitting(&self) -> Option<Vec<u8>> {
        let mut beacon = self.clone();
        loop {
            if let Some(bytes) = beacon.encode() {
                return Some(bytes);
            }
            if beacon.agents.is_empty() && beacon.capabilities.is_empty() {
                return None;
            }
            let keep = beacon.agents.len() / 2;
            beacon.agents.truncate(keep);
            beacon.capabilities.clear();
        }
    }

    /// 解码并做协议/字段校验；任何不合规都返回 `Err`（调用方丢弃即可）。
    pub fn decode(bytes: &[u8]) -> Result<Beacon, String> {
        if bytes.len() > MAX_BEACON_BYTES {
            return Err(format!("beacon too large: {} bytes", bytes.len()));
        }
        let beacon: Beacon =
            serde_json::from_slice(bytes).map_err(|e| format!("beacon json invalid: {e}"))?;
        if beacon.kind != BEACON_KIND {
            return Err(format!("foreign beacon kind: {}", beacon.kind));
        }
        if beacon.version <= 0 || beacon.version > BEACON_VERSION {
            return Err(format!("unsupported beacon version: {}", beacon.version));
        }
        if beacon.instance_id.trim().is_empty() || beacon.name.trim().is_empty() {
            return Err("beacon missing instance_id/name".to_string());
        }
        Ok(beacon)
    }

    /// 归一化：截断字段长度、裁剪名册数量、校验 base_url 形状。
    fn sanitized(mut self) -> Beacon {
        self.instance_id = clamp_field(&self.instance_id);
        self.name = clamp_field(&self.name);
        self.auth = clamp_field(&self.auth);
        self.base_url = self.base_url.and_then(|url| {
            let trimmed = url.trim();
            if trimmed.len() > 200 || !trimmed.starts_with("http") {
                return None;
            }
            Some(trimmed.trim_end_matches('/').to_string())
        });
        self.agents = self
            .agents
            .iter()
            .map(|a| clamp_field(a))
            .filter(|a| !a.is_empty())
            .take(MAX_ROSTER_ENTRIES)
            .collect();
        self.capabilities = self
            .capabilities
            .iter()
            .map(|c| clamp_field(c))
            .filter(|c| !c.is_empty())
            .take(8)
            .collect();
        self
    }
}

/// 目录里的一个对端快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredPeer {
    pub instance_id: String,
    pub name: String,
    pub base_url: Option<String>,
    pub auth: String,
    pub agents: Vec<String>,
    pub capabilities: Vec<String>,
    /// 信标来源地址（对端真实 IP，用于提示匹配与排障）。
    pub source: SocketAddr,
    pub last_seen: u64,
}

impl DiscoveredPeer {
    /// 从（已校验的）信标构造目录项。
    pub fn from_beacon(beacon: Beacon, source: SocketAddr, now: u64) -> Self {
        let beacon = beacon.sanitized();
        Self {
            instance_id: beacon.instance_id,
            name: beacon.name,
            base_url: beacon.base_url,
            auth: beacon.auth,
            agents: beacon.agents,
            capabilities: beacon.capabilities,
            source,
            last_seen: now,
        }
    }

    /// 是否需要 Bearer 密钥才能投递。
    pub fn requires_bearer(&self) -> bool {
        self.auth.eq_ignore_ascii_case("bearer")
    }

    /// `name@peer` 里的 `peer` 提示是否命中本对端：实例名、实例 id、
    /// base_url 子串或来源 IP 任意一个匹配即可。
    pub fn matches_hint(&self, hint: &str) -> bool {
        let hint = hint.trim().to_ascii_lowercase();
        if hint.is_empty() {
            return false;
        }
        if self.name.to_ascii_lowercase() == hint || self.instance_id.to_ascii_lowercase() == hint {
            return true;
        }
        if let Some(url) = &self.base_url {
            if url.to_ascii_lowercase().contains(&hint) {
                return true;
            }
        }
        self.source.ip().to_string() == hint
    }

    /// 名册里是否声明了某个目标（远端寻址前的粗校验）。
    pub fn has_agent(&self, target: &str) -> bool {
        let target = target.trim();
        self.agents.iter().any(|a| a == target)
    }
}

/// 进程级对端目录：按 `instance_id` 去重，后到覆盖。
#[derive(Debug, Default)]
pub struct PeerDirectory {
    peers: HashMap<String, DiscoveredPeer>,
}

impl PeerDirectory {
    pub fn new() -> Self {
        Self::default()
    }

    /// 写入/刷新一个对端；返回是否为**新**实例（用于触发立即回发信标）。
    pub fn upsert(&mut self, peer: DiscoveredPeer) -> bool {
        let is_new = !self.peers.contains_key(&peer.instance_id);
        self.peers.insert(peer.instance_id.clone(), peer);
        is_new
    }

    /// 清理超过 `ttl_secs` 未刷新的对端；返回清理数量。
    pub fn prune(&mut self, now: u64, ttl_secs: u64) -> usize {
        let before = self.peers.len();
        self.peers
            .retain(|_, peer| now.saturating_sub(peer.last_seen) <= ttl_secs);
        before - self.peers.len()
    }

    /// 稳定排序的全部对端（按 name → instance_id）。
    pub fn list(&self) -> Vec<DiscoveredPeer> {
        let mut out: Vec<DiscoveredPeer> = self.peers.values().cloned().collect();
        out.sort_by(|a, b| {
            a.name
                .cmp(&b.name)
                .then_with(|| a.instance_id.cmp(&b.instance_id))
        });
        out
    }

    pub fn get(&self, instance_id: &str) -> Option<&DiscoveredPeer> {
        self.peers.get(instance_id)
    }

    pub fn len(&self) -> usize {
        self.peers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.peers.is_empty()
    }
}

/// 进程级共享目录：discovery 接收任务写，`/agent-mail discover` 与出站路由读。
pub fn shared_peer_directory() -> Arc<parking_lot::Mutex<PeerDirectory>> {
    static DIR: std::sync::OnceLock<Arc<parking_lot::Mutex<PeerDirectory>>> =
        std::sync::OnceLock::new();
    DIR.get_or_init(|| Arc::new(parking_lot::Mutex::new(PeerDirectory::default())))
        .clone()
}

/// 处理一条收到的数据报：解码 → 丢弃自己发的 → 写目录。
///
/// 返回 `Ok(true)` 表示这是**新**实例（调用方据此立刻回发一次信标）。
/// 纯函数式入口（不碰 socket），便于单测。
pub fn ingest_datagram(
    dir: &mut PeerDirectory,
    self_instance_id: &str,
    source: SocketAddr,
    bytes: &[u8],
    now: u64,
) -> Result<bool, String> {
    let beacon = Beacon::decode(bytes)?;
    if beacon.instance_id == self_instance_id {
        return Ok(false);
    }
    Ok(dir.upsert(DiscoveredPeer::from_beacon(beacon, source, now)))
}

/// 用一次「假连接」问内核：从本机到 `target` 会走哪块网卡。
/// 只取 UDP connect（不发任何包）。
pub fn local_lan_ip(target: SocketAddrV4) -> Option<Ipv4Addr> {
    let sock = std::net::UdpSocket::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))).ok()?;
    sock.connect(SocketAddr::V4(target)).ok()?;
    match sock.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_unspecified() => Some(ip),
        _ => None,
    }
}

/// 枚举本机全部可用的 IPv4 网卡地址（UP、非回环、非链路本地），稳定排序去重。
///
/// **为什么不能只靠内核默认路由**：多网卡机器（WiFi + 有线 + VPN + docker0）
/// 上默认路由往往指向 VPN / 容器网桥，只 join 一次会让「同一局域网的对端」
/// 互相看不见。这里返回全部地址，接收端逐个 join、发送端逐个指定出口。
///
/// 非 unix 平台返回空列表 → 调用方退回内核默认行为。
#[cfg(unix)]
pub fn local_ipv4_interfaces() -> Vec<Ipv4Addr> {
    let mut out: Vec<Ipv4Addr> = Vec::new();
    // SAFETY: getifaddrs 成功时返回的链表由 freeifaddrs 释放；链表节点及其
    // ifa_addr 在释放前一直有效，且我们只读取字段、不保留裸指针。
    unsafe {
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut head) != 0 {
            return out;
        }
        let mut cur = head;
        while !cur.is_null() {
            let ifa = &*cur;
            // ifa_flags 在不同 libc 绑定里是 i32 / u32，用 as _ 让两侧同型。
            let up = (ifa.ifa_flags as u32 & (libc::IFF_UP as u32)) != 0;
            if up && !ifa.ifa_addr.is_null() {
                let family = (*ifa.ifa_addr).sa_family as i32;
                if family == libc::AF_INET as i32 {
                    let sin = ifa.ifa_addr as *const libc::sockaddr_in;
                    let ip = Ipv4Addr::from(u32::from_be((*sin).sin_addr.s_addr));
                    if !ip.is_loopback() && !ip.is_unspecified() && !ip.is_link_local() {
                        out.push(ip);
                    }
                }
            }
            cur = ifa.ifa_next;
        }
        libc::freeifaddrs(head);
    }
    out.sort();
    out.dedup();
    out
}

/// 非 unix 平台没有 getifaddrs：返回空列表，调用方退回内核默认路由。
#[cfg(not(unix))]
pub fn local_ipv4_interfaces() -> Vec<Ipv4Addr> {
    Vec::new()
}

/// 指定组播的**出口网卡**（`IP_MULTICAST_IF`）。
///
/// tokio 只封装了 join/leave/ttl/loop，没有出口选择；不指定的话内核按
/// 默认路由发，多网卡机器上信标会从 VPN / 容器网桥发出去而本局域网对端收不到。
/// 返回 `Err` 时调用方应跳过该网卡（不中断整体发现）。
#[cfg(unix)]
pub fn set_multicast_egress_v4(socket: &UdpSocket, iface: Ipv4Addr) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let addr = libc::in_addr {
        s_addr: u32::from_ne_bytes(iface.octets()),
    };
    // SAFETY: fd 来自存活的 UdpSocket；optval 指向栈上的 in_addr，长度一致。
    let rc = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_IP,
            libc::IP_MULTICAST_IF,
            &addr as *const libc::in_addr as *const libc::c_void,
            std::mem::size_of::<libc::in_addr>() as libc::socklen_t,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// 非 unix 平台不支持显式出口选择：恒返回 Unsupported，调用方跳过即可。
#[cfg(not(unix))]
pub fn set_multicast_egress_v4(_socket: &UdpSocket, _iface: Ipv4Addr) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "IP_MULTICAST_IF is not available on this platform",
    ))
}

fn new_instance_id() -> String {
    let raw = uuid::Uuid::new_v4().to_string();
    raw.chars().filter(|c| *c != '-').take(12).collect()
}

/// `spawn_discovery` 的运行期句柄（也用于 `/agent-mail status` 展示）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryHandle {
    pub instance_id: String,
    pub listening: Option<SocketAddr>,
    /// 是否成功加入组播组；`false` 表示只靠单播兜底。
    pub multicast: bool,
    pub advertised_base_url: Option<String>,
    pub unicast_targets: Vec<SocketAddr>,
    /// 实际参与收发的网卡地址（空 = 退回内核默认路由）。
    pub interfaces: Vec<Ipv4Addr>,
    /// 组播 TTL（1 = 仅本子网）。
    pub ttl: u32,
}

/// 启动发现收发任务。
///
/// - `inbox_port`：本机 AgentMail listener 端口；`None` 表示本机没有对外 listener。
/// - `auth_bearer`：本机 listener 是否要求 Bearer 密钥（写进信标，让对端提前知道）。
///
/// 失败只影响发现能力本身（返回 `Err`），不影响 AgentMail 收发。
pub async fn spawn_discovery(
    cfg: DiscoveryConfig,
    hub: SharedAgentRouter,
    inbox_port: Option<u16>,
    auth_bearer: bool,
) -> Result<DiscoveryHandle, String> {
    if !cfg.enabled {
        return Err("discovery disabled (set STAR_AGENT_DISCOVERY=1)".to_string());
    }
    if cfg.group.is_none() && cfg.unicast_targets.is_empty() {
        return Err(
            "discovery has no target: set STAR_AGENT_DISCOVERY_ADDR=<group>[:<port>] \
             (multicast group belongs to your network environment, there is no default) \
             or STAR_AGENT_DISCOVERY_UNICAST=<addr:port,...>"
                .to_string(),
        );
    }

    let bind_addr = SocketAddr::from((Ipv4Addr::UNSPECIFIED, cfg.port));
    let socket = UdpSocket::bind(bind_addr)
        .await
        .map_err(|e| format!("bind discovery udp {bind_addr}: {e}"))?;
    let listening = socket.local_addr().ok();

    // 网卡选择跟随网络环境：显式指定 > 自动枚举全部可用网卡 > 内核默认路由。
    let interfaces: Vec<Ipv4Addr> = match cfg.iface {
        Some(ip) => vec![ip],
        None => local_ipv4_interfaces(),
    };
    let join_targets: Vec<Ipv4Addr> = if interfaces.is_empty() {
        vec![Ipv4Addr::UNSPECIFIED]
    } else {
        interfaces.clone()
    };
    let mut joined = 0usize;
    if let Some(group) = cfg.group {
        for iface in &join_targets {
            match socket.join_multicast_v4(group, *iface) {
                Ok(()) => joined += 1,
                Err(e) => crate::utils::logging::append_debug_log_line(&format!(
                    "[DISCOVERY] multicast join {group} on {iface} failed: {e}"
                )),
            }
        }
    }
    let multicast = joined > 0;
    if cfg.group.is_some() && !multicast {
        crate::utils::logging::append_debug_log_line(
            "[DISCOVERY] no multicast join succeeded; falling back to unicast targets",
        );
    }
    // TTL=1 只在本子网传播（默认不向局域网外泄露）；不回环给自己
    // （仍按 instance_id 过滤，兜底双保险）。
    let _ = socket.set_multicast_ttl_v4(cfg.ttl);
    let _ = socket.set_multicast_loop_v4(false);

    let group_v4 = SocketAddrV4::new(cfg.group.unwrap_or(Ipv4Addr::UNSPECIFIED), cfg.port);
    let advertised_base_url = match (inbox_port, local_lan_ip(group_v4)) {
        (Some(port), Some(ip)) => Some(format!("http://{ip}:{port}")),
        _ => None,
    };
    let instance_id = new_instance_id();
    let socket = Arc::new(socket);
    let announce_now = Arc::new(Notify::new());

    // 接收任务：解码 → 写目录 → 陌生实例立刻回发信标。
    {
        let rx = socket.clone();
        let dir = shared_peer_directory();
        let self_id = instance_id.clone();
        let announce = announce_now.clone();
        let ttl = cfg.ttl_secs();
        tokio::spawn(async move {
            let mut buf = vec![0u8; MAX_BEACON_BYTES + 512];
            loop {
                let Ok((n, source)) = rx.recv_from(&mut buf).await else {
                    break;
                };
                if n > MAX_BEACON_BYTES {
                    continue;
                }
                let now = now_secs();
                let outcome = {
                    let mut guard = dir.lock();
                    guard.prune(now, ttl);
                    ingest_datagram(&mut guard, &self_id, source, &buf[..n], now)
                };
                match outcome {
                    Ok(true) => announce.notify_one(),
                    Ok(false) => {}
                    Err(_) => continue,
                }
            }
        });
    }

    // 发送任务：开场连发三次，之后按间隔发送；被唤醒时立即补发一次。
    {
        let tx = socket.clone();
        let announce = announce_now.clone();
        let cfg = cfg.clone();
        let instance_id = instance_id.clone();
        let interfaces = interfaces.clone();
        tokio::spawn(async move {
            for _ in 0..3 {
                announce_once(
                    &tx,
                    &cfg,
                    &hub,
                    &instance_id,
                    &interfaces,
                    inbox_port,
                    auth_bearer,
                )
                .await;
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            loop {
                tokio::select! {
                    _ = announce.notified() => {
                        // 轻微去抖：同一批新对端只回发一次。
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                    _ = tokio::time::sleep(Duration::from_secs(cfg.interval_secs)) => {}
                }
                announce_once(
                    &tx,
                    &cfg,
                    &hub,
                    &instance_id,
                    &interfaces,
                    inbox_port,
                    auth_bearer,
                )
                .await;
            }
        });
    }

    Ok(DiscoveryHandle {
        instance_id,
        listening,
        multicast,
        advertised_base_url,
        unicast_targets: cfg.unicast_targets.clone(),
        interfaces,
        ttl: cfg.ttl,
    })
}

async fn announce_once(
    socket: &UdpSocket,
    cfg: &DiscoveryConfig,
    hub: &SharedAgentRouter,
    instance_id: &str,
    interfaces: &[Ipv4Addr],
    inbox_port: Option<u16>,
    auth_bearer: bool,
) {
    let agents = { hub.lock().await.addressable_targets() };
    let auth = if auth_bearer { "bearer" } else { "none" }.to_string();

    // 组播：逐网卡发，每块网卡声明**自己那侧的** base_url，对端拿到的地址才可达。
    // 不指定出口时内核走默认路由（多网卡机器常是 VPN/网桥），本局域网对端收不到。
    if let Some(group_addr) = cfg.group {
        let group = SocketAddr::from((group_addr, cfg.port));
        let egress: Vec<Option<Ipv4Addr>> = if interfaces.is_empty() {
            vec![None]
        } else {
            interfaces.iter().copied().map(Some).collect()
        };
        for iface in egress {
            let base_url = match (iface, inbox_port) {
                (Some(ip), Some(port)) => Some(format!("http://{ip}:{port}")),
                (None, Some(port)) => local_lan_ip(SocketAddrV4::new(group_addr, cfg.port))
                    .map(|ip| format!("http://{ip}:{port}")),
                _ => None,
            };
            let beacon = Beacon {
                kind: BEACON_KIND.to_string(),
                version: BEACON_VERSION,
                instance_id: instance_id.to_string(),
                name: cfg.instance_name.clone(),
                base_url,
                auth: auth.clone(),
                agents: agents.clone(),
                capabilities: vec!["agent-mail".to_string()],
                ts: now_secs(),
            };
            let Some(bytes) = beacon.encode_fitting() else {
                crate::utils::logging::append_debug_log_line(
                    "[DISCOVERY] beacon encode failed; skipping announce",
                );
                continue;
            };
            if let Some(ip) = iface {
                if let Err(e) = set_multicast_egress_v4(socket, ip) {
                    crate::utils::logging::append_debug_log_line(&format!(
                        "[DISCOVERY] cannot set multicast egress to {ip}: {e}; skipping this NIC"
                    ));
                    continue;
                }
            }
            if let Err(e) = socket.send_to(&bytes, group).await {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[DISCOVERY] multicast send to {group} via {iface:?} failed: {e}"
                ));
            }
        }
    }

    // 单播兜底：组播不可用 / 未配置组时的唯一通道。
    if cfg.unicast_targets.is_empty() {
        return;
    }
    let fallback = Beacon {
        kind: BEACON_KIND.to_string(),
        version: BEACON_VERSION,
        instance_id: instance_id.to_string(),
        name: cfg.instance_name.clone(),
        base_url: inbox_port.and_then(|port| {
            interfaces
                .first()
                .map(|ip| format!("http://{ip}:{port}"))
                .or_else(|| {
                    local_lan_ip(SocketAddrV4::new(
                        cfg.group.unwrap_or(Ipv4Addr::UNSPECIFIED),
                        cfg.port,
                    ))
                    .map(|ip| format!("http://{ip}:{port}"))
                })
        }),
        auth,
        agents,
        capabilities: vec!["agent-mail".to_string()],
        ts: now_secs(),
    };
    let Some(bytes) = fallback.encode_fitting() else {
        crate::utils::logging::append_debug_log_line(
            "[DISCOVERY] beacon encode failed; skipping unicast announce",
        );
        return;
    };
    for target in &cfg.unicast_targets {
        if let Err(e) = socket.send_to(&bytes, target).await {
            crate::utils::logging::append_debug_log_line(&format!(
                "[DISCOVERY] unicast send to {target} failed: {e}"
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::messaging::hub::{new_shared_router, AgentRouter};

    fn sample_beacon(instance_id: &str, name: &str) -> Beacon {
        Beacon {
            kind: BEACON_KIND.to_string(),
            version: BEACON_VERSION,
            instance_id: instance_id.to_string(),
            name: name.to_string(),
            base_url: Some("http://10.0.0.7:7901".to_string()),
            auth: "bearer".to_string(),
            agents: vec!["researcher".to_string(), "coder".to_string()],
            capabilities: vec!["agent-mail".to_string()],
            ts: 1_700_000_000,
        }
    }

    fn peer(instance_id: &str, name: &str, source: &str, last_seen: u64) -> DiscoveredPeer {
        DiscoveredPeer::from_beacon(
            sample_beacon(instance_id, name),
            source.parse().expect("source addr"),
            last_seen,
        )
    }

    #[test]
    fn beacon_round_trips() {
        let beacon = sample_beacon("abc123", "host-a");
        let bytes = beacon.encode().expect("encode");
        let decoded = Beacon::decode(&bytes).expect("decode");
        assert_eq!(decoded, beacon);
    }

    #[test]
    fn decode_rejects_foreign_and_oversized_payloads() {
        // 非本协议
        assert!(Beacon::decode(br#"{"kind":"other","version":1}"#).is_err());
        // 非法 JSON
        assert!(Beacon::decode(b"not json").is_err());
        // 未来版本
        let mut future = sample_beacon("id1", "host");
        future.version = BEACON_VERSION + 1;
        let bytes = future.encode().expect("encode");
        assert!(Beacon::decode(&bytes).is_err());
        // 缺 instance_id
        let mut missing = sample_beacon("id1", "host");
        missing.instance_id = "   ".to_string();
        let bytes = missing.encode().expect("encode");
        assert!(Beacon::decode(&bytes).is_err());
        // 超大包
        let oversized = vec![b'{'; MAX_BEACON_BYTES + 1];
        assert!(Beacon::decode(&oversized).is_err());
    }

    #[test]
    fn encode_fitting_shrinks_roster_until_it_fits() {
        let mut beacon = sample_beacon("id1", "host");
        beacon.agents = (0..MAX_ROSTER_ENTRIES)
            .map(|i| format!("agent-with-a-very-long-identifier-to-blow-the-beacon-budget-{i}"))
            .collect();
        // 先确认原始体积确实超限，否则这个用例没有意义。
        assert!(beacon.encode().is_none(), "fixture should overflow");
        let bytes = beacon.encode_fitting().expect("shrunk beacon should fit");
        assert!(bytes.len() <= MAX_BEACON_BYTES);
        let decoded = Beacon::decode(&bytes).expect("shrunk beacon still valid");
        assert!(decoded.agents.len() < MAX_ROSTER_ENTRIES);
        assert_eq!(decoded.instance_id, "id1");
    }

    #[test]
    fn sanitized_clamps_fields_and_drops_bad_base_url() {
        let mut beacon = sample_beacon("id1", "host");
        beacon.base_url = Some("ftp://10.0.0.7:7901/".to_string());
        beacon.agents = (0..40).map(|i| format!("a{i}")).collect();
        let peer = DiscoveredPeer::from_beacon(beacon, "10.0.0.7:9530".parse().unwrap(), 1);
        assert!(peer.base_url.is_none(), "non-http base_url must be dropped");
        assert_eq!(peer.agents.len(), MAX_ROSTER_ENTRIES);
        assert!(peer.requires_bearer());
    }

    #[test]
    fn ingest_ignores_self_and_dedupes_by_instance_id() {
        let mut dir = PeerDirectory::new();
        let source: SocketAddr = "10.0.0.9:9530".parse().unwrap();
        let mine = sample_beacon("self-id", "me").encode().expect("encode");
        assert_eq!(
            ingest_datagram(&mut dir, "self-id", source, &mine, 10).expect("ingest"),
            false
        );
        assert!(dir.is_empty());

        let theirs = sample_beacon("peer-id", "host-b").encode().expect("encode");
        assert_eq!(
            ingest_datagram(&mut dir, "self-id", source, &theirs, 10).expect("ingest"),
            true
        );
        // 同一实例再次出现：不是新实例，只刷新 last_seen。
        assert_eq!(
            ingest_datagram(&mut dir, "self-id", source, &theirs, 25).expect("ingest"),
            false
        );
        assert_eq!(dir.len(), 1);
        assert_eq!(dir.get("peer-id").expect("peer").last_seen, 25);

        // 垃圾包不影响目录。
        assert!(ingest_datagram(&mut dir, "self-id", source, b"garbage", 30).is_err());
        assert_eq!(dir.len(), 1);
    }

    #[test]
    fn directory_prunes_expired_peers() {
        let mut dir = PeerDirectory::new();
        assert!(dir.upsert(peer("a", "host-a", "10.0.0.1:9530", 100)));
        assert!(dir.upsert(peer("b", "host-b", "10.0.0.2:9530", 100)));
        assert_eq!(dir.prune(200, 60), 2);
        assert!(dir.is_empty());

        // a 已超过 ttl（200-130=70 > 60），b 仍在窗口内（200-190=10）。
        assert!(dir.upsert(peer("a", "host-a", "10.0.0.1:9530", 130)));
        assert!(dir.upsert(peer("b", "host-b", "10.0.0.2:9530", 190)));
        assert_eq!(dir.prune(200, 60), 1);
        assert_eq!(dir.list().len(), 1);
        assert_eq!(dir.list()[0].instance_id, "b");
    }

    #[test]
    fn peer_hint_matches_name_id_url_and_source_ip() {
        let p = peer("abc123", "host-a", "10.0.0.7:9530", 1);
        assert!(p.matches_hint("host-a"));
        assert!(p.matches_hint("HOST-A"));
        assert!(p.matches_hint("abc123"));
        assert!(p.matches_hint("10.0.0.7"));
        assert!(p.matches_hint("7901"), "base_url substring should match");
        assert!(!p.matches_hint("host-z"));
        assert!(!p.matches_hint(""));
        assert!(p.has_agent("researcher"));
        assert!(!p.has_agent("writer"));
    }

    #[test]
    fn config_defaults_are_off_and_ttl_is_three_periods() {
        let cfg = DiscoveryConfig::default();
        assert!(!cfg.enabled);
        assert!(!cfg.forward_to_discovered);
        assert_eq!(cfg.port, DEFAULT_PORT);
        assert_eq!(cfg.ttl_secs(), 45);
    }

    #[tokio::test]
    async fn unicast_announce_reaches_a_peer_socket_and_lands_in_directory() {
        // 组播在 CI/容器里常不可用，这里只验证单播兜底链路端到端可用。
        let receiver = UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("bind fake peer");
        let receiver_addr = receiver.local_addr().expect("fake peer addr");

        let mut cfg = DiscoveryConfig::default();
        cfg.enabled = true;
        cfg.interval_secs = 2;
        cfg.port = 0; // 让内核分配，避免测试间端口冲突
        cfg.unicast_targets = vec![receiver_addr];
        cfg.instance_name = "test-host".to_string();

        let hub = new_shared_router();
        let handle = spawn_discovery(cfg, hub.clone(), Some(7901), false)
            .await
            .expect("spawn discovery");
        assert!(!handle.instance_id.is_empty());
        assert!(handle.listening.is_some());

        let mut buf = vec![0u8; MAX_BEACON_BYTES + 64];
        let (n, source) =
            tokio::time::timeout(Duration::from_secs(5), receiver.recv_from(&mut buf))
                .await
                .expect("beacon should arrive")
                .expect("recv ok");
        let beacon = Beacon::decode(&buf[..n]).expect("valid beacon");
        assert_eq!(beacon.kind, BEACON_KIND);
        assert_eq!(beacon.instance_id, handle.instance_id);
        assert_eq!(beacon.name, "test-host");
        assert_eq!(beacon.auth, "none");
        assert!(beacon.capabilities.iter().any(|c| c == "agent-mail"));

        // 收到的信标按真实流程入目录。
        let mut dir = PeerDirectory::new();
        assert_eq!(
            ingest_datagram(&mut dir, "someone-else", source, &buf[..n], 42).expect("ingest"),
            true
        );
        let listed = dir.list();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "test-host");
    }

    #[tokio::test]
    async fn disabled_config_does_not_bind_anything() {
        let cfg = DiscoveryConfig::default();
        let hub: SharedAgentRouter = new_shared_router();
        let err = spawn_discovery(cfg, hub, None, false)
            .await
            .expect_err("disabled must not spawn");
        assert!(err.contains("disabled"));
    }

    #[test]
    fn hub_addressable_targets_lists_identities_and_aliases() {
        let mut router = AgentRouter::new();
        // identity / agent_id / name 三个入口都可能被远端用来寻址。
        router.register_entry("coder", "agent-1", Some("researcher".to_string()));
        router.register_entry("writer", "agent-2", None);
        let targets = router.addressable_targets();
        assert!(targets.contains(&"coder".to_string()), "identity key");
        assert!(targets.contains(&"agent-1".to_string()), "agent_id alias");
        assert!(targets.contains(&"researcher".to_string()), "name alias");
        assert!(targets.contains(&"writer".to_string()));
        let mut sorted = targets.clone();
        sorted.sort();
        assert_eq!(targets, sorted, "output must be stably sorted");

        // 终态 agent 不应再被声明为可寻址目标（否则远端会一直往空箱投递）。
        router.unregister("agent-2");
        let after = router.addressable_targets();
        assert!(!after.contains(&"writer".to_string()));
        assert!(!after.contains(&"agent-2".to_string()));
        assert!(after.contains(&"coder".to_string()));
    }
}
