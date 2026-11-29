use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::wps_com::types::{CapabilitySelfCheckReport, ConversionError, DocumentKind, Engine};

pub const DEFAULT_PEER_PORT: u16 = 24569;
pub const MULTICAST_ADDR: &str = "239.255.42.68";
pub const BEACON_MAGIC: &str = "ALEXPDF1";
pub const BEACON_INTERVAL_SECS: u64 = 2;
pub const GOSSIP_INTERVAL_SECS: u64 = 3;
pub const PEER_STALE_AFTER_SECS: u64 = 8;
pub const LEASE_TTL_SECS: u64 = 8;
pub const CIRCUIT_OPEN_SECS: u64 = 30;
pub const CIRCUIT_FAILURE_THRESHOLD: u32 = 2;
pub const MAX_REMOTE_FAILOVER_ATTEMPTS: usize = 3;
pub const DEFAULT_LIVENESS_INTERVAL_MS: u64 = 1_500;
pub const DEFAULT_LIVENESS_TIMEOUT_MS: u64 = 1_200;
pub const DEFAULT_STREAM_CHUNK_TIMEOUT_MS: u64 = 5_000;

pub const HDR_ORIGIN_NODE: &str = "x-alexpdf-origin-node";
pub const HDR_VISITED_NODES: &str = "x-alexpdf-visited";
pub const HDR_HOP_BUDGET: &str = "x-alexpdf-hop-budget";
pub const HDR_TIMESTAMP: &str = "x-alexpdf-timestamp";
pub const HDR_NONCE: &str = "x-alexpdf-nonce";
pub const HDR_SIGNATURE: &str = "x-alexpdf-signature";
pub const HDR_LEASE_ID: &str = "x-alexpdf-lease-id";
pub const HDR_DURATION_MS: &str = "x-alexpdf-duration-ms";
pub const HDR_FILE_SIZE: &str = "x-alexpdf-file-size";
pub const HDR_EXECUTED_BY: &str = "x-alexpdf-executed-by";
pub const HDR_ERROR_CODE: &str = "x-alexpdf-error-code";

/// 持久化的集群配置（随 DesktopSettings 一并保存）。
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct ClusterConfig {
  pub node_id: String,
  pub node_name: String,
  /// 是否将本机空闲算力广播并共享给局域网其他节点（开启前强制经过真实转换自检）。
  pub share_compute_enabled: bool,
  /// 旧版会将默认值 auto_route_enabled=true 写入配置，无法据此判断用户同意上传。
  /// 新的持久化字段仅在用户通过控制接口启用后为 true。接口仍使用 auto_route_enabled。
  #[serde(rename = "outbound_routing_opt_in")]
  pub auto_route_enabled: bool,
  /// 批量多文件转换时，是否自动跨多台在线空闲设备并行分片加速。
  pub parallel_batch_enabled: bool,
  pub peer_port: u16,
  /// 本机允许同时接纳的局域网并发+排队任务上限（1..=10）。
  pub max_shared_queue: u32,
  /// 可选集群共享密钥；非空时所有信标与节点间 RPC 强制校验 HMAC-SHA256。
  pub cluster_secret: Option<String>,
  /// 手动配置的跨网段/禁广播环境种子节点（格式 `ip:port` 或 `ip`）。
  pub seed_peers: Vec<String>,
  /// 免防火墙反向连接模式（主动连接网关长轮询领任务，0 本地入站端口）。
  pub worker_pull_enabled: bool,
  /// 反向连接目标网关地址（如 `http://192.168.1.10:24570`）。
  pub worker_gateway_url: Option<String>,
}

impl Default for ClusterConfig {
  fn default() -> Self {
    Self {
      node_id: Uuid::new_v4().to_string(),
      node_name: default_node_name(),
      share_compute_enabled: false,
      auto_route_enabled: false,
      parallel_batch_enabled: false,
      peer_port: DEFAULT_PEER_PORT,
      max_shared_queue: 2,
      cluster_secret: None,
      seed_peers: Vec::new(),
      worker_pull_enabled: false,
      worker_gateway_url: None,
    }
  }
}

pub fn default_node_name() -> String {
  std::env::var("COMPUTERNAME")
    .or_else(|_| std::env::var("HOSTNAME"))
    .ok()
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty())
    .unwrap_or_else(|| "AlexPDF-Node".to_string())
}

/// 节点实时负载与能力遥测快照（在 UDP 广播信标与 `/peer/v1/status` 中交换）。
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct NodeTelemetrySnapshot {
  pub node_id: String,
  pub node_name: String,
  pub peer_port: u16,
  pub version: String,
  pub sharing_active: bool,
  pub word_available: bool,
  pub excel_available: bool,
  pub in_flight: u32,
  pub queued_tasks: u32,
  pub reserved_leases: u32,
  pub max_shared_queue: u32,
  pub ewma_latency_ms: u64,
  pub total_handled_local: u64,
  pub total_handled_peer: u64,
  pub total_failures: u64,
  #[serde(default)]
  pub known_peers: Vec<String>,
}

impl NodeTelemetrySnapshot {
  pub fn supports_kind(&self, kind: DocumentKind) -> bool {
    match kind {
      DocumentKind::Word => self.word_available,
      DocumentKind::Excel => self.excel_available,
    }
  }

  pub fn current_load(&self) -> u32 {
    self
      .in_flight
      .saturating_add(self.queued_tasks)
      .saturating_add(self.reserved_leases)
  }

  pub fn has_capacity(&self) -> bool {
    self.sharing_active && self.current_load() < self.max_shared_queue.max(1)
  }
}

/// 前端与诊断接口展示的单台局域网同伴节点视图。
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PeerNodeView {
  pub node_id: String,
  pub node_name: String,
  pub address: String,
  pub online: bool,
  pub sharing_active: bool,
  pub word_available: bool,
  pub excel_available: bool,
  pub in_flight: u32,
  pub queued_tasks: u32,
  pub reserved_leases: u32,
  pub max_shared_queue: u32,
  pub ewma_latency_ms: u64,
  pub rtt_ms: Option<u64>,
  pub circuit_state: String,
  pub load_score_ms: u64,
  pub delegated_succeeded: u64,
  pub delegated_failed: u64,
  pub last_seen_secs_ago: u64,
  pub discovery_source: String,
}

/// `GET /api/cluster/status` 聚合响应。
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ClusterStatusResponse {
  pub node_id: String,
  pub node_name: String,
  pub local_ip: Option<String>,
  pub peer_port: u16,
  pub share_compute_enabled: bool,
  pub sharing_active: bool,
  pub auto_route_enabled: bool,
  pub parallel_batch_enabled: bool,
  pub max_shared_queue: u32,
  pub cluster_secret_configured: bool,
  pub seed_peers: Vec<String>,
  pub worker_pull_enabled: bool,
  pub worker_pull_active: bool,
  pub worker_connected: bool,
  pub worker_gateway_url: Option<String>,
  pub self_check: Option<CapabilitySelfCheckReport>,
  pub local_telemetry: NodeTelemetrySnapshot,
  pub peers: Vec<PeerNodeView>,
}

/// 两阶段准入预检请求（`/peer/v1/admit`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdmitRequest {
  pub engine: Option<Engine>,
  pub kind: String,
  pub file_size: u64,
}

/// 两阶段准入预检响应。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdmitResponse {
  pub engine: Option<Engine>,
  pub accepted: bool,
  pub lease_id: Option<String>,
  pub reason: Option<String>,
  pub snapshot: NodeTelemetrySnapshot,
}

/// 编译期防环类型 1：仅允许由本机入口（HTTP `/api/convert*` 或 `watcher`）构造，可进入 `ClusterRouter`。
pub struct LocalIngressJob {
  pub kind: DocumentKind,
  pub engine: Option<Engine>,
  pub original_name: String,
  pub input_path: PathBuf,
  pub output_path: PathBuf,
  pub cancel: Option<Arc<AtomicBool>>,
}

/// 编译期防环类型 2：仅在 `/peer/v1/convert` 内部构造，只能走本机直转执行器，物理上不可进入 `ClusterRouter`。
pub struct PeerDelegatedJob {
  pub(crate) kind: DocumentKind,
  pub(crate) engine: Option<Engine>,
  pub(crate) input_path: PathBuf,
  pub(crate) output_path: PathBuf,
}

/// 单次路由转换成功结果（含执行节点溯源信息）。
#[derive(Debug, Clone)]
pub struct RoutedConversionOutput {
  pub output_path: PathBuf,
  pub file_size: u64,
  pub duration_ms: u128,
  /// `"本机"` 或远端节点标识（如 `"Design-PC-B (192.168.1.22:24569)"`）。
  pub executed_by: String,
}

/// 区分「可跨机故障转移的节点环境错误」与「不可重试的文档确定性错误」。
pub fn is_retriable_on_peer(err: &ConversionError) -> bool {
  match err {
    ConversionError::ComUnavailable(_)
    | ConversionError::Timeout(_)
    | ConversionError::ExportFailed(_)
    | ConversionError::Io(_)
    | ConversionError::Unknown(_) => true,
    ConversionError::PasswordProtected(_)
    | ConversionError::FileCorrupted(_)
    | ConversionError::UnsupportedFormat(_)
    | ConversionError::FileNotFound(_)
    | ConversionError::Cancelled => false,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn classifies_retriable_vs_terminal_errors_correctly() {
    assert!(is_retriable_on_peer(&ConversionError::ComUnavailable("no wps".into())));
    assert!(is_retriable_on_peer(&ConversionError::Timeout(30)));
    assert!(is_retriable_on_peer(&ConversionError::ExportFailed("rpc dead".into())));

    assert!(!is_retriable_on_peer(&ConversionError::PasswordProtected("encrypted".into())));
    assert!(!is_retriable_on_peer(&ConversionError::FileCorrupted("bad zip".into())));
    assert!(!is_retriable_on_peer(&ConversionError::UnsupportedFormat("txt".into())));
    assert!(!is_retriable_on_peer(&ConversionError::Cancelled));
  }
}
