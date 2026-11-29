//! 局域网 P2P 算力共享与智能负载均衡核心管理器 (`ClusterManager`)。

pub mod auth;
pub mod discovery;
pub mod metrics;
pub mod peer_server;
pub mod reachability;
pub mod router;
pub mod types;
pub mod worker_client;
pub mod worker_hub;

use std::collections::HashSet;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Local;
use dashmap::DashMap;
use parking_lot::RwLock;
use tokio::sync::{Semaphore, watch};
use tracing::{info, warn};
use uuid::Uuid;

use crate::wps_com;
use crate::wps_com::process_kill::KillTracker;
use crate::wps_com::types::{
  CapabilitySelfCheckReport, ConversionError, ConversionResult, DocumentKind, Engine,
  EngineSelfCheckItem,
};

use self::discovery::{detect_primary_lan_ip, normalize_peer_address};
use self::metrics::{LeaseTable, LocalLoadMetrics, PeerCircuitBreaker};
use self::router::{compute_load_cost_ms, CandidatePeer};
use self::types::{
  ClusterConfig, ClusterStatusResponse, NodeTelemetrySnapshot, PeerDelegatedJob, PeerNodeView,
  DEFAULT_LIVENESS_INTERVAL_MS, DEFAULT_LIVENESS_TIMEOUT_MS, DEFAULT_STREAM_CHUNK_TIMEOUT_MS,
  PEER_STALE_AFTER_SECS,
};

const SELF_CHECK_TIMEOUT_SECS: u64 = 20;
const AUTO_DEGRADE_FAILURE_LIMIT: u32 = 3;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 转换与自检执行后端抽象：生产环境使用 Windows COM 实现，测试环境可注入多节点仿真后端。
pub trait ConversionBackend: Send + Sync + 'static {
  /// 毫秒级快速探测本机是否安装了对应引擎（不拉起 COM 进程）。
  fn quick_probe(&self, engine: Engine, kind: DocumentKind) -> bool;

  fn self_check<'a>(
    &'a self,
    engine: Engine,
    permit_pool: &'a Arc<Semaphore>,
  ) -> BoxFuture<'a, CapabilitySelfCheckReport>;

  /// 调用方已持有 `permit_pool` 信号量许可时执行单文件转换。
  fn convert_file<'a>(
    &'a self,
    kind: DocumentKind,
    engine: Option<Engine>,
    input: &'a Path,
    output: &'a Path,
    timeout_secs: u64,
    cancel: Option<Arc<AtomicBool>>,
  ) -> BoxFuture<'a, Result<ConversionResult, ConversionError>>;
}

/// 生产默认后端：真实调用 `wps_com` 并受超时与 `KillTracker` 保护。
pub struct RealComBackend;

impl ConversionBackend for RealComBackend {
  fn quick_probe(&self, engine: Engine, kind: DocumentKind) -> bool {
    wps_com::check_engine(engine, kind).is_ok()
  }

  fn self_check<'a>(
    &'a self,
    engine: Engine,
    permit_pool: &'a Arc<Semaphore>,
  ) -> BoxFuture<'a, CapabilitySelfCheckReport> {
    Box::pin(async move {
      let _permit = permit_pool.clone().acquire_owned().await.expect("permit");
      let word = run_single_self_check(engine, DocumentKind::Word).await;
      let excel = run_single_self_check(engine, DocumentKind::Excel).await;
      let passed = word.available || excel.available;
      CapabilitySelfCheckReport {
        passed,
        word,
        excel,
        checked_at: Local::now().to_rfc3339(),
      }
    })
  }

  fn convert_file<'a>(
    &'a self,
    kind: DocumentKind,
    override_engine: Option<Engine>,
    input: &'a Path,
    output: &'a Path,
    timeout_secs: u64,
    cancel: Option<Arc<AtomicBool>>,
  ) -> BoxFuture<'a, Result<ConversionResult, ConversionError>> {
    let input_buf = input.to_path_buf();
    let output_buf = output.to_path_buf();
    Box::pin(async move {
      let engine = override_engine.unwrap_or_else(|| crate::settings::read_desktop_settings().engine);
      let mut worker = wps_com::worker::BatchWorker::new(engine, kind, timeout_secs);
      let result = worker.convert(&input_buf, &output_buf, cancel.as_deref()).await;
      worker.close().await;
      result
    })
  }
}

async fn run_single_self_check(engine: Engine, kind: DocumentKind) -> EngineSelfCheckItem {
  let killer = Arc::new(KillTracker::capture());
  let worker_tracker = killer.clone();
  let (tx, rx) = tokio::sync::oneshot::channel();
  std::thread::spawn(move || {
    let item = wps_com::self_check_kind(engine, kind, Some(&worker_tracker));
    let _ = tx.send(item);
  });

  match tokio::time::timeout(Duration::from_secs(SELF_CHECK_TIMEOUT_SECS), rx).await {
    Ok(Ok(item)) => item,
    Ok(Err(_)) => EngineSelfCheckItem {
      kind: kind.label().to_string(),
      available: false,
      prog_id: None,
      latency_ms: None,
      error: Some("自检工作线程异常退出".to_string()),
    },
    Err(_) => {
      let _ = tokio::task::spawn_blocking(move || {
        if killer.terminate_owned_process().is_none() {
          warn!("自检超时，未找到可确认归属的 COM 进程");
        }
      })
      .await;
      EngineSelfCheckItem {
        kind: kind.label().to_string(),
        available: false,
        prog_id: None,
        latency_ms: None,
        error: Some(format!("转换自检超时（>{}s，可能被弹窗阻塞）", SELF_CHECK_TIMEOUT_SECS)),
      }
    }
  }
}

struct PeerEntry {
  address: RwLock<String>,
  snapshot: RwLock<NodeTelemetrySnapshot>,
  rtt_ms: AtomicU64,
  has_rtt: AtomicBool,
  last_seen: RwLock<Instant>,
  source: RwLock<&'static str>,
  circuit: PeerCircuitBreaker,
  /// 本机当前正在发往该同伴节点的并发在途请求数（用于并发派发时即时错峰打散到 B/C/D）。
  client_in_flight: AtomicU32,
  delegated_succeeded: AtomicU64,
  delegated_failed: AtomicU64,
}

pub(crate) struct PeerClientInFlightGuard {
  entry: Arc<PeerEntry>,
  permit: metrics::CircuitPermit,
}

impl Drop for PeerClientInFlightGuard {
  fn drop(&mut self) {
    self.entry.client_in_flight.fetch_sub(1, Ordering::AcqRel);
    self.entry.circuit.release(&self.permit);
  }
}

struct SharingRuntimeHandle {
  shutdown_tx: watch::Sender<bool>,
  bound_port: u16,
}

struct DiscoveryRuntime {
  port: u16,
  stop: watch::Sender<bool>,
  task: tokio::task::JoinHandle<()>,
}

pub struct ClusterManager {
  config: RwLock<ClusterConfig>,
  self_check: RwLock<Option<CapabilitySelfCheckReport>>,
  sharing_active: AtomicBool,
  metrics: Arc<LocalLoadMetrics>,
  leases: Arc<LeaseTable>,
  replay_cache: auth::ReplayCache,
  peers: DashMap<String, Arc<PeerEntry>>,
  backend: Arc<dyn ConversionBackend>,
  permit_pool: Arc<Semaphore>,
  http_client: reqwest::Client,
  sharing_runtime: tokio::sync::Mutex<Option<SharingRuntimeHandle>>,
  udp_enabled: AtomicBool,
  udp_runtime: tokio::sync::Mutex<Option<DiscoveryRuntime>>,
  worker_hub: worker_hub::WorkerHub,
  worker_pull_active: AtomicBool,
  worker_connected: AtomicBool,
  worker_runtime: tokio::sync::Mutex<Option<watch::Sender<bool>>>,
  bind_host: String,
  liveness_interval_ms: AtomicU64,
  liveness_timeout_ms: AtomicU64,
  stream_chunk_timeout_ms: AtomicU64,
}

impl ClusterManager {
  pub fn new(config: ClusterConfig, permit_pool: Arc<Semaphore>) -> Arc<Self> {
    Self::with_backend(config, permit_pool, Arc::new(RealComBackend), "0.0.0.0")
  }

  pub fn with_backend(
    mut config: ClusterConfig,
    permit_pool: Arc<Semaphore>,
    backend: Arc<dyn ConversionBackend>,
    bind_host: &str,
  ) -> Arc<Self> {
    if config.node_id.trim().is_empty() {
      config.node_id = Uuid::new_v4().to_string();
    }
    if config.node_name.trim().is_empty() {
      config.node_name = types::default_node_name();
    }
    config.max_shared_queue = config.max_shared_queue.clamp(1, 10);
    config.cluster_secret = config.cluster_secret.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());

    let http_client = reqwest::Client::builder()
      .redirect(reqwest::redirect::Policy::none())
      .connect_timeout(Duration::from_millis(1500))
      .tcp_keepalive(Duration::from_secs(3))
      .pool_idle_timeout(Duration::from_secs(30))
      .build()
      .expect("cluster http client");

    Arc::new(Self {
      config: RwLock::new(config),
      self_check: RwLock::new(None),
      sharing_active: AtomicBool::new(false),
      metrics: Arc::new(LocalLoadMetrics::new()),
      leases: Arc::new(LeaseTable::default()),
      peers: DashMap::new(),
      replay_cache: auth::ReplayCache::default(),
      backend,
      permit_pool,
      http_client,
      sharing_runtime: tokio::sync::Mutex::new(None),
      udp_enabled: AtomicBool::new(false),
      udp_runtime: tokio::sync::Mutex::new(None),
      worker_hub: worker_hub::WorkerHub::default(),
      worker_pull_active: AtomicBool::new(false),
      worker_connected: AtomicBool::new(false),
      worker_runtime: tokio::sync::Mutex::new(None),
      bind_host: bind_host.to_string(),
      liveness_interval_ms: AtomicU64::new(DEFAULT_LIVENESS_INTERVAL_MS),
      liveness_timeout_ms: AtomicU64::new(DEFAULT_LIVENESS_TIMEOUT_MS),
      stream_chunk_timeout_ms: AtomicU64::new(DEFAULT_STREAM_CHUNK_TIMEOUT_MS),
    })
  }

  /// 调整在途脉搏探活与流读取超时参数（便于仿真测试将秒级探活加速至毫秒级验证）。
  pub fn set_liveness_timings(
    &self,
    interval: Duration,
    ping_timeout: Duration,
    chunk_timeout: Duration,
  ) {
    self
      .liveness_interval_ms
      .store(interval.as_millis().max(10) as u64, Ordering::Release);
    self
      .liveness_timeout_ms
      .store(ping_timeout.as_millis().max(10) as u64, Ordering::Release);
    self
      .stream_chunk_timeout_ms
      .store(chunk_timeout.as_millis().max(20) as u64, Ordering::Release);
  }

  pub(crate) fn stream_chunk_timeout(&self) -> Duration {
    Duration::from_millis(self.stream_chunk_timeout_ms.load(Ordering::Acquire))
  }

  pub(crate) fn liveness_interval(&self) -> Duration {
    Duration::from_millis(self.liveness_interval_ms.load(Ordering::Acquire))
  }

  pub(crate) fn liveness_timeout(&self) -> Duration {
    Duration::from_millis(self.liveness_timeout_ms.load(Ordering::Acquire))
  }

  pub fn worker_hub(&self) -> &worker_hub::WorkerHub {
    &self.worker_hub
  }

  pub fn max_shared_queue(&self) -> u32 {
    self.config.read().max_shared_queue
  }

  pub fn is_worker_pull_active(&self) -> bool {
    self.worker_pull_active.load(Ordering::Acquire)
  }

  pub(crate) fn set_worker_connected(&self, connected: bool) {
    self.worker_connected.store(connected, Ordering::Release);
  }

  pub(crate) fn touch_peer_liveness(&self, node_id: &str) {
    if let Some(entry) = self.peers.get(node_id) {
      *entry.last_seen.write() = Instant::now();
    }
  }

  /// 应用启动后初始化后台发现轮询；若配置开启了 `share_compute_enabled`，则先跑自检再启动广播。
  pub async fn start_background_services(self: &Arc<Self>, enable_udp: bool) {
    discovery::spawn_gossip_poller(Arc::clone(self));
    self.udp_enabled.store(enable_udp, Ordering::Release);

    let wants_share = self.config.read().share_compute_enabled;
    if wants_share {
      if let Err(err) = self.activate_sharing(enable_udp).await {
        warn!("startup cluster self-check rejected sharing: {}", err);
        self.config.write().share_compute_enabled = false;
      }
    }

    let wants_worker = self.config.read().worker_pull_enabled;
    if wants_worker {
      if let Err(err) = self.activate_worker_pull().await {
        warn!("startup outbound worker pull activation skipped: {}", err);
        self.config.write().worker_pull_enabled = false;
      }
    }
    self.sync_udp_discovery().await;
  }

  async fn sync_udp_discovery(self: &Arc<Self>) {
    let mut runtime = self.udp_runtime.lock().await;
    let enabled = self.udp_enabled.load(Ordering::Acquire)
      && (self.is_sharing_active() || !self.is_worker_pull_active());
    let port = self.peer_port();
    if enabled && runtime.as_ref().is_some_and(|r| r.port == port && !r.task.is_finished()) {
      return;
    }
    if let Some(old) = runtime.take() {
      let _ = old.stop.send(true);
      let _ = old.task.await;
    }
    if enabled {
      let (stop, rx) = watch::channel(false);
      let task = tokio::spawn(discovery::run_udp_discovery(Arc::clone(self), port, rx));
      *runtime = Some(DiscoveryRuntime { port, stop, task });
    }
  }

  /// 执行真实转换能力自检并更新缓存报告（若通过还会用实测耗时校准初始 EWMA）。
  pub async fn run_self_check(&self) -> CapabilitySelfCheckReport {
    let engine = crate::settings::read_desktop_settings().engine;
    let report = self.backend.self_check(engine, &self.permit_pool).await;
    if let Some(ms) = report.word.latency_ms.or(report.excel.latency_ms) {
      self.metrics.seed_latency_ms(ms);
    }
    *self.self_check.write() = Some(report.clone());
    report
  }

  /// 开启算力共享与广播（强制门禁：必须通过真实转换自检，且至少 Word 或 Excel 一项可用）。
  pub async fn activate_sharing(self: &Arc<Self>, spawn_udp_sender: bool) -> Result<CapabilitySelfCheckReport, String> {
    let report = self.run_self_check().await;
    if !report.passed {
      self.deactivate_sharing().await;
      let word_err = report.word.error.as_deref().unwrap_or("不可用");
      let excel_err = report.excel.error.as_deref().unwrap_or("不可用");
      return Err(format!(
        "本机转换能力自检未通过，无法开启算力广播（Word: {}；Excel: {}）",
        word_err, excel_err
      ));
    }

    let mut runtime_guard = self.sharing_runtime.lock().await;
    let desired_port = self.peer_port();
    if let Some(existing) = runtime_guard.as_ref() {
      if existing.bound_port == desired_port && self.sharing_active.load(Ordering::Acquire) {
        return Ok(report);
      }
    }
    if let Some(old) = runtime_guard.take() {
      let _ = old.shutdown_tx.send(true);
    }

    let (listener, local_addr) = peer_server::bind_peer_listener(&self.bind_host, desired_port)
      .await
      .map_err(|e| format!("绑定集群协同端口 {}:{} 失败: {}", self.bind_host, desired_port, e))?;
    let actual_port = local_addr.port();
    self.config.write().peer_port = actual_port;

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mgr_http = Arc::clone(self);
    let rx_http = shutdown_rx.clone();
    tokio::spawn(async move {
      peer_server::run_peer_http_server(listener, mgr_http, rx_http).await;
    });

    if spawn_udp_sender { self.udp_enabled.store(true, Ordering::Release); }

    self.sharing_active.store(true, Ordering::Release);
    self.config.write().share_compute_enabled = true;
    *runtime_guard = Some(SharingRuntimeHandle {
      shutdown_tx,
      bound_port: actual_port,
    });
    self.sync_udp_discovery().await;
    info!(
      "cluster compute sharing activated on port {} (word={}, excel={})",
      actual_port, report.word.available, report.excel.available
    );
    Ok(report)
  }

  pub async fn deactivate_sharing(self: &Arc<Self>) {
    let mut runtime = self.sharing_runtime.lock().await;
    let was_active = self.sharing_active.swap(false, Ordering::AcqRel);
    self.config.write().share_compute_enabled = false;
    if was_active {
      discovery::send_goodbye_beacon_sync(self);
    }
    if let Some(handle) = runtime.take() {
      let _ = handle.shutdown_tx.send(true);
    }
    self.sync_udp_discovery().await;
  }

  /// 进程退出或操作系统关机前同步广播告别信标，让局域网同伴瞬间摘除本机。
  pub fn announce_graceful_leave_sync(&self) {
    if self.sharing_active.swap(false, Ordering::AcqRel) {
      discovery::send_goodbye_beacon_sync(self);
    }
    self.worker_pull_active.store(false, Ordering::Release);
    self.worker_connected.store(false, Ordering::Release);
  }

  /// 开启零入站端口反向连接网关模式（强制先过真实 PDF 导出自检 + 网关双向握手）。
  pub async fn activate_worker_pull(self: &Arc<Self>) -> Result<CapabilitySelfCheckReport, String> {
    let secret = self.worker_secret()?;
    let raw_gw = self
      .config
      .read()
      .worker_gateway_url
      .clone()
      .unwrap_or_default();
    let Some(gateway_url) = worker_client::normalize_gateway_url(&raw_gw) else {
      self.deactivate_worker_pull().await;
      return Err("请先填写有效的网关节点地址（例如 192.168.1.10:24570）".to_string());
    };

    let report = self.run_self_check().await;
    if !report.passed {
      self.deactivate_worker_pull().await;
      let word_err = report.word.error.as_deref().unwrap_or("不可用");
      let excel_err = report.excel.error.as_deref().unwrap_or("不可用");
      return Err(format!(
        "本机转换能力自检未通过，无法开启反向节点共享（Word: {}；Excel: {}）",
        word_err, excel_err
      ));
    }

    worker_client::probe_gateway_handshake(self, &gateway_url, &secret).await?;

    let mut guard = self.worker_runtime.lock().await;
    {
      let mut cfg = self.config.write();
      if cfg.cluster_secret.as_ref() != Some(&secret) {
        return Err("集群口令已更改，请重新连接网关".to_string());
      }
      cfg.worker_gateway_url = Some(gateway_url.clone());
      cfg.worker_pull_enabled = true;
    }
    if let Some(old_stop) = guard.take() {
      let _ = old_stop.send(true);
    }

    let (stop_tx, stop_rx) = watch::channel(false);
    let mgr_loop = Arc::clone(self);
    tokio::spawn(async move {
      worker_client::run_outbound_worker_loop(mgr_loop, gateway_url, stop_rx).await;
    });

    self.worker_pull_active.store(true, Ordering::Release);
    self.worker_connected.store(true, Ordering::Release);
    *guard = Some(stop_tx);
    self.sync_udp_discovery().await;
    Ok(report)
  }

  pub async fn deactivate_worker_pull(self: &Arc<Self>) {
    let mut runtime = self.worker_runtime.lock().await;
    self.worker_pull_active.store(false, Ordering::Release);
    self.worker_connected.store(false, Ordering::Release);
    self.config.write().worker_pull_enabled = false;
    if let Some(stop_tx) = runtime.take() {
      let _ = stop_tx.send(true);
    }
    self.sync_udp_discovery().await;
  }

  pub async fn update_worker_pull_config(
    self: &Arc<Self>,
    enabled: Option<bool>,
    gateway_url: Option<String>,
  ) -> Result<(), String> {
    let mut url_changed = false;
    if let Some(raw) = gateway_url {
      let trimmed = raw.trim();
      let normalized = if trimmed.is_empty() {
        None
      } else {
        Some(
          worker_client::normalize_gateway_url(trimmed)
            .ok_or_else(|| format!("无效的网关地址: {}", trimmed))?,
        )
      };
      let mut cfg = self.config.write();
      if cfg.worker_gateway_url != normalized {
        cfg.worker_gateway_url = normalized;
        url_changed = true;
      }
    }

    let target_enabled = enabled.unwrap_or_else(|| self.config.read().worker_pull_enabled);
    if target_enabled {
      if url_changed && self.is_worker_pull_active() {
        self.deactivate_worker_pull().await;
      }
      self.activate_worker_pull().await?;
    } else if enabled == Some(false) {
      self.deactivate_worker_pull().await;
    }
    Ok(())
  }

  /// 更新集群配置并按需热启停算力广播服务。
  pub async fn update_config(
    self: &Arc<Self>,
    node_name: Option<String>,
    share_compute_enabled: Option<bool>,
    auto_route_enabled: Option<bool>,
    parallel_batch_enabled: Option<bool>,
    max_shared_queue: Option<u32>,
    cluster_secret: Option<Option<String>>,
    seed_peers: Option<Vec<String>>,
    spawn_udp_sender: bool,
  ) -> Result<ClusterStatusResponse, String> {
    let mut stop_worker = false;
    {
      let mut cfg = self.config.write();
      if let Some(name) = node_name {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
          cfg.node_name = trimmed.to_string();
        }
      }
      if let Some(auto_route) = auto_route_enabled {
        cfg.auto_route_enabled = auto_route;
      }
      if let Some(parallel) = parallel_batch_enabled {
        cfg.parallel_batch_enabled = parallel;
      }
      if let Some(max_q) = max_shared_queue {
        cfg.max_shared_queue = max_q.clamp(1, 10);
      }
      if let Some(secret_opt) = cluster_secret {
        cfg.cluster_secret = secret_opt
          .map(|s| s.trim().to_string())
          .filter(|s| !s.is_empty());
        stop_worker = cfg.cluster_secret.is_none() && cfg.worker_pull_enabled;
      }
      if let Some(seeds) = seed_peers {
        let port = cfg.peer_port;
        cfg.seed_peers = seeds
          .into_iter()
          .filter_map(|s| normalize_peer_address(&s, port))
          .collect();
      }
    }

    if stop_worker {
      self.deactivate_worker_pull().await;
    }

    if let Some(enable_share) = share_compute_enabled {
      if enable_share {
        self.activate_sharing(spawn_udp_sender).await?;
      } else {
        self.deactivate_sharing().await;
      }
    }

    // 主动探测一次新配置的种子节点
    let seeds = self.seed_peers();
    for seed in seeds {
      let _ = discovery::probe_single_peer(self, &self.http_client, &seed, "seed_gossip").await;
    }

    Ok(self.status_response())
  }

  pub fn current_config(&self) -> ClusterConfig {
    self.config.read().clone()
  }

  pub fn node_id(&self) -> String {
    self.config.read().node_id.clone()
  }

  pub fn node_name(&self) -> String {
    self.config.read().node_name.clone()
  }

  pub fn peer_port(&self) -> u16 {
    self.config.read().peer_port
  }

  pub fn cluster_secret(&self) -> Option<String> {
    self.config.read().cluster_secret.clone()
  }

  pub(crate) fn worker_secret(&self) -> Result<String, &'static str> {
    self.cluster_secret().ok_or("反向连接需要在网关和员工电脑上设置相同的集群口令")
  }

  pub fn seed_peers(&self) -> Vec<String> {
    self.config.read().seed_peers.clone()
  }

  pub fn is_sharing_active(&self) -> bool {
    self.sharing_active.load(Ordering::Acquire)
  }

  pub fn is_auto_route_enabled(&self) -> bool {
    self.config.read().auto_route_enabled
  }

  pub fn is_parallel_batch_enabled(&self) -> bool {
    self.config.read().parallel_batch_enabled
  }

  pub(crate) fn http_client(&self) -> &reqwest::Client {
    &self.http_client
  }

  pub fn metrics(&self) -> &Arc<LocalLoadMetrics> {
    &self.metrics
  }

  /// 对远端同伴开放的精确能力判定：仅认自检已确认通过的文档类型。
  pub fn supports_local_kind(&self, kind: DocumentKind) -> bool {
    if let Some(report) = self.self_check.read().as_ref() {
      return match kind {
        DocumentKind::Word => report.word.available,
        DocumentKind::Excel => report.excel.available,
      };
    }
    false
  }

  /// 本机发起任务时的能力预判：优先看自检缓存，否则走后端毫秒级 `quick_probe`。
  pub(crate) fn may_support_local_kind(&self, kind: DocumentKind, override_engine: Option<Engine>) -> bool {
    if override_engine.is_none() {
      if let Some(report) = self.self_check.read().as_ref() {
        return match kind {
          DocumentKind::Word => report.word.available,
          DocumentKind::Excel => report.excel.available,
        };
      }
    }
    let engine = override_engine.unwrap_or_else(|| crate::settings::read_desktop_settings().engine);
    self.backend.quick_probe(engine, kind)
  }

  /// 判断本机或局域网内是否至少存在一台能处理 `kind` 的节点（用于请求入口快速校验）。
  pub fn has_any_capable_node(&self, kind: DocumentKind, override_engine: Option<Engine>) -> bool {
    if self.may_support_local_kind(kind, override_engine) {
      return true;
    }
    if !self.is_auto_route_enabled() {
      return false;
    }
    let mut visited = HashSet::new();
    visited.insert(self.node_id());
    !self.rank_healthy_peers(kind, &visited).is_empty()
  }

  /// 执行远端同伴委托的一跳任务（由 `PeerDelegatedJob` 类型约束，不可能再次进入 `ClusterRouter`）。
  pub(crate) async fn execute_peer_delegated_job(
    &self,
    job: PeerDelegatedJob,
    queue: metrics::QueueGuard,
  ) -> Result<ConversionResult, ConversionError> {
    self
      .execute_peer_delegated_job_with_cancel(job, queue, None)
      .await
  }

  pub(crate) async fn execute_peer_delegated_job_with_cancel(
    &self,
    job: PeerDelegatedJob,
    queue: metrics::QueueGuard,
    cancel: Option<Arc<AtomicBool>>,
  ) -> Result<ConversionResult, ConversionError> {
    self
      .execute_local_conversion(
        job.kind,
        job.engine,
        &job.input_path,
        &job.output_path,
        cancel,
        true,
        queue,
      )
      .await
  }

  /// 统一的本机转换执行包装器：在等待 Semaphore 期间计入 `queued_tasks`，拿到许可后原子晋升为 `in_flight`。
  pub(crate) async fn execute_local_conversion(
    &self,
    kind: DocumentKind,
    engine: Option<Engine>,
    input: &Path,
    output: &Path,
    cancel: Option<Arc<AtomicBool>>,
    from_peer: bool,
    queue_guard: metrics::QueueGuard,
  ) -> Result<ConversionResult, ConversionError> {
    let permit = self
      .permit_pool
      .clone()
      .acquire_owned()
      .await
      .expect("permit");
    if cancel
      .as_ref()
      .is_some_and(|flag| flag.load(Ordering::SeqCst))
    {
      drop(permit);
      drop(queue_guard);
      return Err(ConversionError::Cancelled);
    }

    let timeout_secs = crate::settings::read_conversion_timeout_secs();
    let in_flight_guard = queue_guard.promote_to_in_flight();

    let res = self
      .backend
      .convert_file(kind, engine, input, output, timeout_secs, cancel)
      .await;
    drop(permit);
    drop(in_flight_guard);

    match &res {
      Ok(ok) => {
        self.metrics.record_success(from_peer, ok.duration_ms as u64);
      }
      Err(err) => {
        let is_com_fault = matches!(
          err,
          ConversionError::ComUnavailable(_) | ConversionError::Timeout(_)
        );
        let streak = self.metrics.record_failure(is_com_fault);
        // 连续多次发生 COM 级故障时自动暂停对外广播，防止故障节点继续吸流量造成黑洞。
        if is_com_fault && streak >= AUTO_DEGRADE_FAILURE_LIMIT && self.is_sharing_active() {
          warn!(
            "local COM failed {} times consecutively; auto-pausing cluster compute sharing",
            streak
          );
          self.sharing_active.store(false, Ordering::Release);
        }
      }
    }
    res
  }

  pub fn local_telemetry_snapshot(&self) -> NodeTelemetrySnapshot {
    self.leases.sweep_expired(&self.metrics);
    let cfg = self.config.read().clone();
    let (word_ok, excel_ok) = match self.self_check.read().as_ref() {
      Some(report) => (report.word.available, report.excel.available),
      None => (
        self.backend.quick_probe(Engine::Auto, DocumentKind::Word),
        self.backend.quick_probe(Engine::Auto, DocumentKind::Excel),
      ),
    };

    NodeTelemetrySnapshot {
      node_id: cfg.node_id,
      node_name: cfg.node_name,
      peer_port: cfg.peer_port,
      version: env!("CARGO_PKG_VERSION").to_string(),
      sharing_active: self.is_sharing_active(),
      word_available: word_ok,
      excel_available: excel_ok,
      in_flight: self.metrics.in_flight.load(Ordering::Acquire),
      queued_tasks: self.metrics.queued_tasks.load(Ordering::Acquire),
      reserved_leases: self.metrics.reserved_leases.load(Ordering::Acquire),
      max_shared_queue: cfg.max_shared_queue,
      ewma_latency_ms: self.metrics.ewma_latency_ms.load(Ordering::Acquire),
      total_handled_local: self.metrics.total_handled_local.load(Ordering::Relaxed),
      total_handled_peer: self.metrics.total_handled_peer.load(Ordering::Relaxed),
      total_failures: self.metrics.total_failures.load(Ordering::Relaxed),
      known_peers: self.known_peer_addresses(),
    }
  }

  pub fn upsert_peer_snapshot(
    &self,
    address: String,
    snapshot: NodeTelemetrySnapshot,
    rtt_ms: Option<u64>,
    source: &'static str,
  ) {
    if snapshot.node_id == self.node_id() {
      return;
    }
    let id = snapshot.node_id.clone();
    let vacant = match self.peers.entry(id) {
      dashmap::mapref::entry::Entry::Vacant(vacant) => vacant,
      dashmap::mapref::entry::Entry::Occupied(existing) => {
        let existing = existing.get();
        *existing.address.write() = address;
        *existing.snapshot.write() = snapshot;
        *existing.last_seen.write() = Instant::now();
        *existing.source.write() = source;
        if let Some(rtt) = rtt_ms {
          existing.rtt_ms.store(rtt, Ordering::Release);
          existing.has_rtt.store(true, Ordering::Release);
        }
        return;
      }
    };

    let entry = Arc::new(PeerEntry {
      address: RwLock::new(address),
      snapshot: RwLock::new(snapshot),
      rtt_ms: AtomicU64::new(rtt_ms.unwrap_or(0)),
      has_rtt: AtomicBool::new(rtt_ms.is_some()),
      last_seen: RwLock::new(Instant::now()),
      source: RwLock::new(source),
      circuit: PeerCircuitBreaker::default(),
      client_in_flight: AtomicU32::new(0),
      delegated_succeeded: AtomicU64::new(0),
      delegated_failed: AtomicU64::new(0),
    });
    vacant.insert(entry);
  }

  pub(crate) fn enter_peer_client_inflight(&self, node_id: &str) -> Option<PeerClientInFlightGuard> {
    let entry = self.peers.get(node_id)?.value().clone();
    let permit = entry.circuit.begin_request()?;
    entry.client_in_flight.fetch_add(1, Ordering::AcqRel);
    Some(PeerClientInFlightGuard { entry, permit })
  }

  pub fn record_peer_outcome(&self, node_id: &str, succeeded: bool, rtt_ms: Option<u64>) {
    let Some(entry) = self.peers.get(node_id) else {
      return;
    };
    if let Some(rtt) = rtt_ms {
      entry.rtt_ms.store(rtt, Ordering::Release);
      entry.has_rtt.store(true, Ordering::Release);
    }
    if succeeded {
      entry.circuit.on_success();
      entry.delegated_succeeded.fetch_add(1, Ordering::Relaxed);
    } else {
      entry.circuit.on_failure();
      entry.delegated_failed.fetch_add(1, Ordering::Relaxed);
    }
  }

  /// 当检测到远端机器断电/失联或连接彻底断开时：立即将其标记为过期离线并跳闸熔断，
  /// 确保同一批次的其他并发任务零延迟绕开该死机节点。
  pub fn mark_peer_unreachable(&self, node_id: &str) {
    let Some(entry) = self.peers.get(node_id) else {
      return;
    };
    entry.circuit.trip_open();
    entry.delegated_failed.fetch_add(1, Ordering::Relaxed);
    if let Some(expired) = Instant::now().checked_sub(Duration::from_secs(PEER_STALE_AFTER_SECS + 5)) {
      *entry.last_seen.write() = expired;
    }
  }

  /// 收到同伴发来的主动关机/关闭共享告别信标时，立即将其置为 `sharing_active = false`。
  pub fn mark_peer_graceful_leave(&self, node_id: &str) {
    if let Some(entry) = self.peers.get(node_id) {
      entry.snapshot.write().sharing_active = false;
    }
  }

  /// 在途任务专属脉搏守护：周期性向正在执行转换的远端节点发送轻量异步 `/peer/v1/ping`。
  /// 正常节点即使阻塞线程满负荷跑 WPS/Office COM，异步运行时仍会在毫秒级响应 ping；
  /// 一旦远端突然断电或蓝屏，连续 2 次 ping 超时即返回失联原因以斩断半开死连接。
  pub(crate) async fn monitor_peer_liveness(&self, peer_address: &str) -> String {
    let interval = Duration::from_millis(self.liveness_interval_ms.load(Ordering::Acquire));
    let timeout = Duration::from_millis(self.liveness_timeout_ms.load(Ordering::Acquire));
    let ping_url = format!("http://{}/peer/v1/ping", peer_address);
    let self_id = self.node_id();
    let mut missed = 0u8;

    loop {
      tokio::time::sleep(interval).await;
      let challenge = auth::Challenge::new(self_id.clone(), "GET:/peer/v1/ping");
      let req = self
        .http_client
        .get(&ping_url)
        .timeout(timeout);
      let req = challenge.authorize(req, self.cluster_secret().as_deref());

      match req.send().await {
        Ok(resp) if resp.status().is_success() => {
          missed = 0;
        }
        _ => {
          missed += 1;
          if missed >= 2 {
            return format!(
              "远端节点 {} 在转换期间连续心跳失联（疑似突然断电或关机），已自动中断等待并重路由",
              peer_address
            );
          }
        }
      }
    }
  }

  pub(crate) fn rank_healthy_peers(
    &self,
    kind: DocumentKind,
    visited: &HashSet<String>,
  ) -> Vec<CandidatePeer> {
    let now = Instant::now();
    let stale_limit = Duration::from_secs(PEER_STALE_AFTER_SECS);
    let self_id = self.node_id();
    let mut out = Vec::new();

    for item in self.peers.iter() {
      let entry = item.value();
      let node_id = item.key().clone();
      if node_id == self_id || visited.contains(&node_id) {
        continue;
      }
      if now.duration_since(*entry.last_seen.read()) > stale_limit {
        continue;
      }
      let mut snap = entry.snapshot.read().clone();
      let local_pending = entry.client_in_flight.load(Ordering::Acquire);
      snap.in_flight = snap.in_flight.saturating_add(local_pending);
      if !snap.has_capacity() || !snap.supports_kind(kind) {
        continue;
      }
      if !entry.circuit.is_eligible() {
        continue;
      }
      let rtt = entry
        .has_rtt
        .load(Ordering::Acquire)
        .then(|| entry.rtt_ms.load(Ordering::Acquire));
      let cost_ms = compute_load_cost_ms(&snap, rtt, false);
      out.push(CandidatePeer {
        node_id,
        node_name: snap.node_name,
        address: entry.address.read().clone(),
        cost_ms,
      });
    }

    out.sort_by_key(|c| c.cost_ms);
    out
  }

  pub fn prune_stale_peers(&self, max_age: Duration) {
    let now = Instant::now();
    let seeds: HashSet<String> = self.seed_peers().into_iter().collect();
    let mut to_remove = Vec::new();
    for item in self.peers.iter() {
      let age = now.duration_since(*item.value().last_seen.read());
      // 非静态种子的临时广播节点超过 5 倍过期窗口后清理出列表。
      if age > max_age.saturating_mul(5) && !seeds.contains(&*item.value().address.read()) {
        to_remove.push(item.key().clone());
      }
    }
    for id in to_remove {
      self.peers.remove(&id);
    }
  }

  pub fn known_peer_addresses(&self) -> Vec<String> {
    let now = Instant::now();
    let stale_limit = Duration::from_secs(PEER_STALE_AFTER_SECS);
    self
      .peers
      .iter()
      .filter(|item| now.duration_since(*item.value().last_seen.read()) <= stale_limit)
      .map(|item| item.value().address.read().clone())
      .filter(|addr| !addr.starts_with(worker_hub::PULL_ADDR_PREFIX))
      .take(16)
      .collect()
  }

  pub fn has_peer_address(&self, raw_addr: &str) -> bool {
    let Some(norm) = normalize_peer_address(raw_addr, self.peer_port()) else {
      return false;
    };
    self.peers.iter().any(|item| *item.value().address.read() == norm)
  }

  pub async fn probe_peer_manually(&self, raw_addr: &str) -> Result<PeerNodeView, String> {
    let snap = discovery::probe_single_peer(self, &self.http_client, raw_addr, "seed_gossip")
      .await
      .map_err(|e| e.to_string())?;
    self
      .peer_views()
      .into_iter()
      .find(|p| p.node_id == snap.node_id)
      .ok_or_else(|| "未找到探测后的节点记录".to_string())
  }

  pub fn peer_views(&self) -> Vec<PeerNodeView> {
    let now = Instant::now();
    let stale_limit = Duration::from_secs(PEER_STALE_AFTER_SECS);
    let mut views: Vec<PeerNodeView> = self
      .peers
      .iter()
      .map(|item| {
        let entry = item.value();
        let snap = entry.snapshot.read().clone();
        let age = now.duration_since(*entry.last_seen.read());
        let rtt = entry
          .has_rtt
          .load(Ordering::Acquire)
          .then(|| entry.rtt_ms.load(Ordering::Acquire));
        let cost = compute_load_cost_ms(&snap, rtt, false);
        PeerNodeView {
          node_id: snap.node_id,
          node_name: snap.node_name,
          address: entry.address.read().clone(),
          online: age <= stale_limit,
          sharing_active: snap.sharing_active,
          word_available: snap.word_available,
          excel_available: snap.excel_available,
          in_flight: snap.in_flight,
          queued_tasks: snap.queued_tasks,
          reserved_leases: snap.reserved_leases,
          max_shared_queue: snap.max_shared_queue,
          ewma_latency_ms: snap.ewma_latency_ms,
          rtt_ms: rtt,
          circuit_state: entry.circuit.state_label().to_string(),
          load_score_ms: cost,
          delegated_succeeded: entry.delegated_succeeded.load(Ordering::Relaxed),
          delegated_failed: entry.delegated_failed.load(Ordering::Relaxed),
          last_seen_secs_ago: age.as_secs(),
          discovery_source: (*entry.source.read()).to_string(),
        }
      })
      .collect();
    views.sort_by(|a, b| {
      b.online
        .cmp(&a.online)
        .then_with(|| a.load_score_ms.cmp(&b.load_score_ms))
        .then_with(|| a.node_name.cmp(&b.node_name))
    });
    views
  }

  pub fn status_response(&self) -> ClusterStatusResponse {
    let cfg = self.config.read().clone();
    ClusterStatusResponse {
      node_id: cfg.node_id,
      node_name: cfg.node_name,
      local_ip: detect_primary_lan_ip().map(|ip| ip.to_string()),
      peer_port: cfg.peer_port,
      share_compute_enabled: cfg.share_compute_enabled,
      sharing_active: self.is_sharing_active(),
      auto_route_enabled: cfg.auto_route_enabled,
      parallel_batch_enabled: cfg.parallel_batch_enabled,
      max_shared_queue: cfg.max_shared_queue,
      cluster_secret_configured: cfg
        .cluster_secret
        .as_ref()
        .is_some_and(|s| !s.trim().is_empty()),
      seed_peers: cfg.seed_peers,
      worker_pull_enabled: cfg.worker_pull_enabled,
      worker_pull_active: self.is_worker_pull_active(),
      worker_connected: self.worker_connected.load(Ordering::Acquire),
      worker_gateway_url: cfg.worker_gateway_url,
      self_check: self.self_check.read().clone(),
      local_telemetry: self.local_telemetry_snapshot(),
      peers: self.peer_views(),
    }
  }
}

#[cfg(test)]
mod discovery_mode_tests {
  use super::*;

  #[tokio::test]
  async fn reverse_only_mode_releases_the_udp_discovery_port() {
    let probe = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    let manager = ClusterManager::new(
      ClusterConfig { peer_port: port, ..Default::default() },
      Arc::new(Semaphore::new(1)),
    );
    manager.udp_enabled.store(true, Ordering::Release);
    manager.sync_udp_discovery().await;
    tokio::time::timeout(Duration::from_secs(2), async {
      loop {
        if std::net::UdpSocket::bind(("0.0.0.0", port)).is_err() { break; }
        tokio::time::sleep(Duration::from_millis(10)).await;
      }
    }).await.expect("passive discovery should bind the configured UDP port");

    manager.worker_pull_active.store(true, Ordering::Release);
    manager.sync_udp_discovery().await;
    assert!(manager.udp_runtime.lock().await.is_none());
    // Allow the I/O driver to process socket deregistration on macOS.
    tokio::time::timeout(Duration::from_secs(2), async {
      loop {
        match std::net::UdpSocket::bind(("0.0.0.0", port)) {
          Ok(_) => break,
          Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
            tokio::time::sleep(Duration::from_millis(10)).await;
          }
          Err(err) => panic!("could not verify released UDP port: {err}"),
        }
      }
    }).await.expect("reverse-only worker must release its UDP listener");
  }
}
