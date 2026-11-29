//! 局域网 API 网关运行时（默认 `0.0.0.0:24570`），供外部后端服务或自动化脚本跨机调用。
//!
//! 安全边界：
//! 1. 默认关闭，开启前强制校验长度 >= 16 位的 Bearer Token，并采用 SHA-256 定长常量时间比对。
//! 2. 物理级路由隔离：仅挂载健康检查、转换、任务查询、产物下载与反向节点轮询接口，不挂载本机配置或更新接口。
//! 3. 拦截携带浏览器 `Origin` 请求头的跨域请求，仅面向服务端/脚本客户端开放。
//! 4. 忽略外部客户端传入的本地路径参数，所有产物强制写入隔离的 `gateway-spool` 暂存目录并按 TTL 自动清理。

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::{
  extract::{DefaultBodyLimit, Request, State},
  http::{header, Method, StatusCode},
  middleware::{self, Next},
  response::{IntoResponse, Response},
  routing::{get, post},
  Json, Router,
};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tracing::{info, warn};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::cluster::discovery::detect_primary_lan_ip;
use crate::cluster::worker_hub;
use crate::handlers::{
  convert::{convert_batch, convert_batch_from_urls, convert_from_url, convert_single},
  result::get_result,
  status::{cancel_task, get_queue, get_status, get_task_report_csv},
};
use crate::http_server::MAX_BODY_SIZE;
use crate::state::AppState;

pub const DEFAULT_GATEWAY_PORT: u16 = 24570;
pub const MIN_GATEWAY_TOKEN_LEN: usize = 16;
pub const DEFAULT_SPOOL_TTL_SECS: u64 = 7_200;
pub const MIN_SPOOL_TTL_SECS: u64 = 300;
pub const MAX_SPOOL_TTL_SECS: u64 = 86_400;

/// 标记转换请求的入口平面，用于隔离本机控制面与局域网网关数据面。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallerScope {
  LocalControl,
  LanGateway,
}

impl CallerScope {
  pub(crate) fn as_str(self) -> &'static str {
    match self {
      Self::LocalControl => "local_control",
      Self::LanGateway => "lan_gateway",
    }
  }

  /// 本机控制台管理所有任务。网关只可管理经网关创建的任务。
  pub(crate) fn permits(self, source: Self) -> bool {
    self == Self::LocalControl || self == source
  }

  pub(crate) fn history_source_filter(self) -> Option<&'static str> {
    match self {
      Self::LocalControl => None,
      Self::LanGateway => Some(self.as_str()),
    }
  }
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct GatewayConfig {
  #[serde(rename = "lan_gateway_opt_in")]
  pub enabled: bool,
  pub port: u16,
  pub spool_ttl_secs: u64,
}

impl Default for GatewayConfig {
  fn default() -> Self {
    Self {
      enabled: false,
      port: DEFAULT_GATEWAY_PORT,
      spool_ttl_secs: DEFAULT_SPOOL_TTL_SECS,
    }
  }
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct GatewayStatusResponse {
  pub enabled: bool,
  pub active: bool,
  pub bind_port: u16,
  pub lan_ip: Option<String>,
  pub endpoint_url: Option<String>,
  pub spool_ttl_secs: u64,
  pub token_configured: bool,
  pub token_valid_for_gateway: bool,
}

struct GatewayListenerHandle {
  shutdown_tx: watch::Sender<bool>,
  bound_port: u16,
}

pub struct GatewayManager {
  config: RwLock<GatewayConfig>,
  api_token: RwLock<Option<String>>,
  active: AtomicBool,
  bind_host: String,
  spool_root: PathBuf,
  listener_handle: tokio::sync::Mutex<Option<GatewayListenerHandle>>,
}

impl GatewayManager {
  pub fn new(config: GatewayConfig, api_token: Option<String>) -> Arc<Self> {
    let spool_root = std::env::temp_dir().join("alexpdf-gateway-spool");
    Self::with_options(config, api_token, "0.0.0.0", spool_root)
  }

  pub fn with_options(
    mut config: GatewayConfig,
    api_token: Option<String>,
    bind_host: &str,
    spool_root: PathBuf,
  ) -> Arc<Self> {
    config.spool_ttl_secs = config
      .spool_ttl_secs
      .clamp(MIN_SPOOL_TTL_SECS, MAX_SPOOL_TTL_SECS);
    let clean_token = api_token
      .map(|t| t.trim().to_string())
      .filter(|t| !t.is_empty());

    Arc::new(Self {
      config: RwLock::new(config),
      api_token: RwLock::new(clean_token),
      active: AtomicBool::new(false),
      bind_host: bind_host.to_string(),
      spool_root,
      listener_handle: tokio::sync::Mutex::new(None),
    })
  }

  pub fn current_config(&self) -> GatewayConfig {
    self.config.read().clone()
  }

  pub fn port(&self) -> u16 {
    self.config.read().port
  }

  pub fn spool_ttl_secs(&self) -> u64 {
    self.config.read().spool_ttl_secs
  }

  pub fn is_active(&self) -> bool {
    self.active.load(Ordering::Acquire)
  }

  pub fn api_token(&self) -> Option<String> {
    self.api_token.read().clone()
  }

  pub fn set_api_token(&self, token: Option<String>) -> Result<(), String> {
    self.change_api_token(token, |_| Ok(()))
  }

  pub fn save_api_token(&self, token: Option<String>) -> Result<(), String> {
    self.change_api_token(token, |next| {
      crate::settings::modify_desktop_settings(|desktop| desktop.api_token = next.clone())
        .map_err(|e| e.to_string())
    })
  }

  fn change_api_token(&self, token: Option<String>, persist: impl FnOnce(&Option<String>) -> Result<(), String>) -> Result<(), String> {
    let clean = token
      .map(|t| t.trim().to_string())
      .filter(|t| !t.is_empty());
    let mut current = self.api_token.write();
    if clean.is_none() && self.is_active() {
      return Err("局域网 API 网关正在运行，请先关闭网关模式再停用 API 令牌".to_string());
    }
    if let Some(ref t) = clean {
      if self.is_active() && t.len() < MIN_GATEWAY_TOKEN_LEN {
        return Err(format!(
          "网关模式要求 API 令牌长度不少于 {} 位",
          MIN_GATEWAY_TOKEN_LEN
        ));
      }
    }
    persist(&clean)?;
    *current = clean;
    Ok(())
  }

  pub fn verify_bearer_token(&self, candidate: &str) -> bool {
    let guard = self.api_token.read();
    let Some(expected) = guard.as_deref() else {
      return false;
    };
    if expected.len() < MIN_GATEWAY_TOKEN_LEN {
      return false;
    }
    constant_time_token_eq(expected.as_bytes(), candidate.trim().as_bytes())
  }

  pub fn spool_root(&self) -> &Path {
    &self.spool_root
  }

  pub fn ensure_task_spool_dir(&self, task_id: Uuid) -> std::io::Result<PathBuf> {
    let dir = self.spool_root.join(task_id.to_string());
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
  }

  pub fn is_task_output(&self, id: Uuid, canonical_path: &Path) -> bool {
    self.spool_root.canonicalize().is_ok_and(|root| {
      canonical_path.starts_with(root.join(id.to_string()))
    })
  }

  /// 清理超过保留时长的网关临时产物目录，防止高频业务调用占满磁盘。
  pub fn sweep_spool_older_than(&self, state: &AppState, max_age: Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(&self.spool_root) else {
      return 0;
    };
    let now = SystemTime::now();
    let mut removed = 0usize;
    for entry in entries.flatten() {
      let path = entry.path();
      let Ok(id) = Uuid::parse_str(&entry.file_name().to_string_lossy()) else { continue };
      if let Some(task) = state.tasks.get(&id) {
        let Some(finished) = task.finished_at else { continue };
        if now.duration_since(finished.into()).unwrap_or_default() < max_age { continue; }
      }
      let expired = entry
        .metadata()
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|mtime| now.duration_since(mtime).ok())
        .is_some_and(|age| age >= max_age);
      if expired {
        let ok = if path.is_dir() {
          std::fs::remove_dir_all(&path).is_ok()
        } else {
          std::fs::remove_file(&path).is_ok()
        };
        if ok {
          removed += 1;
        }
      }
    }
    removed
  }

  pub fn status_response(&self) -> GatewayStatusResponse {
    let cfg = self.config.read().clone();
    let token_guard = self.api_token.read();
    let token_configured = token_guard.is_some();
    let token_valid = token_guard
      .as_ref()
      .is_some_and(|t| t.len() >= MIN_GATEWAY_TOKEN_LEN);
    drop(token_guard);

    let lan_ip = detect_primary_lan_ip().map(|ip| ip.to_string());
    let active = self.is_active();
    let endpoint_url = lan_ip.as_ref().map(|ip| format!("http://{}:{}", ip, cfg.port));

    GatewayStatusResponse {
      enabled: cfg.enabled,
      active,
      bind_port: cfg.port,
      lan_ip,
      endpoint_url,
      spool_ttl_secs: cfg.spool_ttl_secs,
      token_configured,
      token_valid_for_gateway: token_valid,
    }
  }

  pub async fn start_background_services(self: &Arc<Self>, state: Arc<AppState>) {
    let background_state = Arc::downgrade(&state);
    tokio::spawn(async move {
      let mut tick = tokio::time::interval(Duration::from_secs(300));
      loop {
        tick.tick().await;
        let Some(state) = background_state.upgrade() else { break };
        let removed = state.gateway.sweep_spool_older_than(&state, Duration::from_secs(state.gateway.spool_ttl_secs()));
        if removed > 0 {
          info!("gateway spool TTL sweeper cleaned {} expired entries", removed);
        }
      }
    });

    if self.config.read().enabled {
      if let Err(err) = self.activate(state).await {
        warn!("startup gateway activation skipped: {}", err);
        self.config.write().enabled = false;
      }
    }
  }

  pub async fn activate(&self, state: Arc<AppState>) -> Result<u16, String> {
    Ok(self.update_config(state, Some(true), None, None).await?.bind_port)
  }

  pub async fn deactivate(&self) {
    let mut listener = self.listener_handle.lock().await;
    self.active.store(false, Ordering::Release);
    self.config.write().enabled = false;
    if let Some(old) = listener.take() {
      let _ = old.shutdown_tx.send(true);
    }
  }

  pub async fn update_config(
    &self,
    state: Arc<AppState>,
    enabled: Option<bool>,
    port: Option<u16>,
    spool_ttl_secs: Option<u64>,
  ) -> Result<GatewayStatusResponse, String> {
    let mut guard = self.listener_handle.lock().await;
    let mut next = self.current_config();
    if let Some(port) = port {
      if (port != 0 && port < 1024) || port == crate::http_server::SERVER_PORT {
        return Err("请选择 1024–65535 范围内且不同于本机控制端口的网关端口".into());
      }
      next.port = port;
    }
    if let Some(ttl) = spool_ttl_secs {
      if !(MIN_SPOOL_TTL_SECS..=MAX_SPOOL_TTL_SECS).contains(&ttl) {
        return Err(format!("缓存清理周期需在 {} - {} 秒之间", MIN_SPOOL_TTL_SECS, MAX_SPOOL_TTL_SECS));
      }
      next.spool_ttl_secs = ttl;
    }
    if let Some(enabled) = enabled { next.enabled = enabled; }

    if !next.enabled {
      if let Some(old) = guard.take() { let _ = old.shutdown_tx.send(true); }
      self.active.store(false, Ordering::Release);
    } else if guard.as_ref().map(|h| h.bound_port) != Some(next.port) {
      if !self.api_token.read().as_ref().is_some_and(|t| t.len() >= MIN_GATEWAY_TOKEN_LEN) {
        return Err(format!("开启网关需要不少于 {} 位的 API 访问令牌", MIN_GATEWAY_TOKEN_LEN));
      }
      std::fs::create_dir_all(&self.spool_root).map_err(|e| format!("创建网关缓存目录失败: {e}"))?;
      let desired_port = next.port;
      let listener = TcpListener::bind((self.bind_host.as_str(), desired_port))
        .await
        .map_err(|e| format!("绑定网关端口 {}:{} 失败: {}", self.bind_host, desired_port, e))?;
      let actual_port = listener
        .local_addr()
        .map_err(|e| format!("读取网关监听地址失败: {}", e))?
        .port();

      // Recheck under the token lock immediately before publishing the listener.
      let token = self.api_token.read();
      if !token.as_ref().is_some_and(|t| t.len() >= MIN_GATEWAY_TOKEN_LEN) {
        return Err("网关令牌已变更，请配置有效令牌后重试".into());
      }
      next.port = actual_port;
      if let Some(old) = guard.take() { let _ = old.shutdown_tx.send(true); }
      let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
      let router = build_gateway_router(state);
      tokio::spawn(async move {
        let serve = axum::serve(
          listener,
          router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
          while !*shutdown_rx.borrow() {
            if shutdown_rx.changed().await.is_err() {
              break;
            }
          }
        });
        if let Err(err) = serve.await {
          warn!("LAN API gateway server exited: {}", err);
        }
      });

      self.active.store(true, Ordering::Release);
      *guard = Some(GatewayListenerHandle {
        shutdown_tx,
        bound_port: actual_port,
      });
      info!("LAN API gateway activated on {}:{}", self.bind_host, actual_port);
    }
    *self.config.write() = next;
    Ok(self.status_response())
  }
}

/// 定长 SHA-256 摘要异或比对，同时隐藏长度与字节差异，消除时序侧信道。
pub fn constant_time_token_eq(expected: &[u8], provided: &[u8]) -> bool {
  let left = Sha256::digest(expected);
  let right = Sha256::digest(provided);
  let mut diff = 0u8;
  for (&a, &b) in left.iter().zip(right.iter()) {
    diff |= a ^ b;
  }
  diff == 0 && expected.len() == provided.len()
}

pub fn build_gateway_router(state: Arc<AppState>) -> Router {
  let gateway_data_plane = Router::new()
    .route("/api/queue", get(get_queue))
    .route("/api/convert", post(convert_single))
    .route("/api/convert-batch", post(convert_batch))
    .route("/api/convert-from-url", post(convert_from_url))
    .route("/api/convert-batch-from-urls", post(convert_batch_from_urls))
    .route("/api/status/:task_id", get(get_status))
    .route("/api/result/:task_id", get(get_result))
    .route("/api/tasks/:task_id/report.csv", get(get_task_report_csv))
    .route("/api/cancel/:task_id", post(cancel_task))
    .layer(middleware::from_fn_with_state(
      Arc::clone(&state),
      gateway_bearer_guard,
    ))
    .with_state(Arc::clone(&state));

  let worker_plane = worker_hub::build_worker_hub_router(Arc::clone(&state.cluster));

  Router::new()
    .route("/health", get(gateway_health))
    .with_state(Arc::clone(&state))
    .merge(gateway_data_plane)
    .nest("/api/gateway/worker", worker_plane)
    .layer(middleware::from_fn(reject_browser_origin))
    .layer(DefaultBodyLimit::max(MAX_BODY_SIZE))
}

async fn reject_browser_origin(req: Request, next: Next) -> Response {
  if req.method() == Method::OPTIONS || req.headers().contains_key(header::ORIGIN) {
    return (
      StatusCode::FORBIDDEN,
      Json(serde_json::json!({
        "success": false,
        "message": "局域网网关接口仅面向后端服务与命令行调用，拒绝浏览器跨域请求",
      })),
    )
      .into_response();
  }
  next.run(req).await
}

async fn gateway_bearer_guard(
  State(state): State<Arc<AppState>>,
  mut req: Request,
  next: Next,
) -> Response {
  if !state.gateway.is_active() {
    return (
      StatusCode::SERVICE_UNAVAILABLE,
      Json(serde_json::json!({
        "success": false,
        "message": "局域网 API 网关未启用",
      })),
    )
      .into_response();
  }

  let provided = req
    .headers()
    .get(header::AUTHORIZATION)
    .and_then(|v| v.to_str().ok())
    .and_then(|s| s.strip_prefix("Bearer "))
    .map(str::trim);

  let Some(token) = provided else {
    return (
      StatusCode::UNAUTHORIZED,
      Json(serde_json::json!({
        "success": false,
        "message": "缺少 Authorization: Bearer <token> 鉴权头",
      })),
    )
      .into_response();
  };

  if !state.gateway.verify_bearer_token(token) {
    return (
      StatusCode::UNAUTHORIZED,
      Json(serde_json::json!({
        "success": false,
        "message": "无效的网关 API 访问令牌",
      })),
    )
      .into_response();
  }

  req.extensions_mut().insert(CallerScope::LanGateway);
  next.run(req).await
}

async fn gateway_health(State(state): State<Arc<AppState>>) -> impl IntoResponse {
  let snap = state.cluster.local_telemetry_snapshot();
  let online_peers = state
    .cluster
    .peer_views()
    .into_iter()
    .filter(|p| p.online && p.sharing_active)
    .count();
  Json(serde_json::json!({
    "status": "ok",
    "mode": "lan_gateway",
    "version": env!("CARGO_PKG_VERSION"),
    "gateway_active": state.gateway.is_active(),
    "local_in_flight": snap.in_flight,
    "local_queued": snap.queued_tasks,
    "online_compute_peers": online_peers,
  }))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn constant_time_token_comparison_matches_exact_token_only() {
    let secret = b"0123456789abcdef0123456789abcdef";
    assert!(constant_time_token_eq(secret, secret));
    assert!(!constant_time_token_eq(secret, b"0123456789abcdef0123456789abcdee"));
    assert!(!constant_time_token_eq(secret, b"short"));
  }
}
