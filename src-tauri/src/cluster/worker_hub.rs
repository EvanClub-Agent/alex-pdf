//! 网关侧反向连接（Worker Pull）调度中心。
//!
//! 员工节点无需监听任何本地端口，仅主动向外长轮询 `/api/gateway/worker/poll` 领任务，
//! 并通过流式 HTTP 下载源文档、上报在途心跳、回传 `%PDF-` 结果。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::{
  body::Body,
  extract::{DefaultBodyLimit, Path as AxumPath, Request, State},
  http::{header, HeaderValue, StatusCode},
  middleware::{self, Next},
  response::{IntoResponse, Response},
  routing::{get, post},
  Extension, Json, Router,
};
use chrono::Utc;
use dashmap::DashMap;
use futures_util::StreamExt;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{oneshot, Notify};
use uuid::Uuid;

use crate::http_server::{MAX_BODY_SIZE, MAX_FILE_SIZE};
use crate::wps_com::types::{ConversionError, DocumentKind, Engine};

use super::auth::{signed_json, Challenge};
use super::router::{CandidatePeer, PeerAttemptOutcome};
use super::types::{
  LocalIngressJob, NodeTelemetrySnapshot, RoutedConversionOutput, HDR_DURATION_MS, HDR_ERROR_CODE,
  HDR_FILE_SIZE, HDR_NONCE, HDR_ORIGIN_NODE, HDR_SIGNATURE, HDR_TIMESTAMP,
};
use super::ClusterManager;

pub const HDR_WORKER_STATUS: &str = "x-alexpdf-worker-status";
pub const PULL_ADDR_PREFIX: &str = "pull://";

type WorkerAuth = Extension<(Challenge, String)>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerPollRequest {
  pub snapshot: NodeTelemetrySnapshot,
  pub wait_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerJobAssignment {
  pub job_id: String,
  pub kind: DocumentKind,
  pub engine: Option<Engine>,
  pub original_name: String,
  pub file_size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerPollResponse {
  pub gateway_node_id: String,
  pub gateway_node_name: String,
  pub assignment: Option<WorkerJobAssignment>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerHeartbeatRequest {
  pub snapshot: NodeTelemetrySnapshot,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerHeartbeatResponse {
  pub ok: bool,
  pub cancel_requested: bool,
}

struct PullCompletedFile {
  temp_path: tempfile::TempPath,
  file_size: u64,
  duration_ms: u128,
}

struct ActivePullJob {
  worker_node_id: String,
  input_path: PathBuf,
  original_name: String,
  file_size: u64,
  output_parent: PathBuf,
  last_heartbeat: RwLock<Instant>,
  available_to_claim: AtomicBool,
  claimed_notify: Notify,
  cancelled: AtomicBool,
  result_tx: Mutex<Option<oneshot::Sender<Result<PullCompletedFile, ConversionError>>>>,
}

struct ActiveJobCleanupGuard<'a> {
  hub: &'a WorkerHub,
  job_id: Uuid,
  worker_node_id: String,
}

impl Drop for ActiveJobCleanupGuard<'_> {
  fn drop(&mut self) {
    self.hub.active_jobs.remove(&self.job_id);
    let id = self.job_id.to_string();
    self.hub.queued_assignments.remove_if_mut(&self.worker_node_id, |_, queue| {
      queue.retain(|a| a.job_id != id);
      queue.is_empty()
    });
  }
}

#[derive(Default)]
pub struct WorkerHub {
  queue_changed: Notify,
  queued_assignments: DashMap<String, VecDeque<WorkerJobAssignment>>,
  active_jobs: DashMap<Uuid, Arc<ActivePullJob>>,
}

impl WorkerHub {
  pub(crate) async fn dispatch_via_pull(
    &self,
    manager: &ClusterManager,
    peer: &CandidatePeer,
    job: &LocalIngressJob,
  ) -> Result<PeerAttemptOutcome, ConversionError> {
    manager.worker_secret().map_err(|msg| ConversionError::ComUnavailable(msg.to_string()))?;
    let Some(_inflight_guard) = manager.enter_peer_client_inflight(&peer.node_id) else {
      return Ok(PeerAttemptOutcome::BusyRejected);
    };

    let file_size = tokio::fs::metadata(&job.input_path)
      .await
      .map(|m| m.len())
      .map_err(|e| ConversionError::FileNotFound(e.to_string()))?;

    if let Some(parent) = job.output_path.parent() {
      tokio::fs::create_dir_all(parent).await?;
    }
    let output_parent = job
      .output_path
      .parent()
      .ok_or_else(|| std::io::Error::other("输出路径缺少父目录"))?
      .to_path_buf();

    let requested_engine = job
      .engine
      .unwrap_or_else(|| crate::settings::read_desktop_settings().engine);
    let job_id = Uuid::new_v4();
    let assignment = WorkerJobAssignment {
      job_id: job_id.to_string(),
      kind: job.kind,
      engine: Some(requested_engine),
      original_name: job.original_name.clone(),
      file_size,
    };

    let (result_tx, result_rx) = oneshot::channel();
    let active = Arc::new(ActivePullJob {
      worker_node_id: peer.node_id.clone(),
      input_path: job.input_path.clone(),
      original_name: job.original_name.clone(),
      file_size,
      output_parent,
      last_heartbeat: RwLock::new(Instant::now()),
      available_to_claim: AtomicBool::new(true),
      claimed_notify: Notify::new(),
      cancelled: AtomicBool::new(false),
      result_tx: Mutex::new(Some(result_tx)),
    });

    self.active_jobs.insert(job_id, Arc::clone(&active));
    let _cleanup = ActiveJobCleanupGuard {
      hub: self,
      job_id,
      worker_node_id: peer.node_id.clone(),
    };

    self.queued_assignments.entry(peer.node_id.clone()).or_default().push_back(assignment);
    self.queue_changed.notify_waiters();
    if tokio::time::timeout(Duration::from_secs(2), active.claimed_notify.notified()).await.is_err()
      && active.available_to_claim.swap(false, Ordering::AcqRel)
    {
      return Ok(PeerAttemptOutcome::BusyRejected);
    }

    let started = Instant::now();
    let liveness_interval = manager.liveness_interval();
    let max_timeout =
      Duration::from_secs(crate::settings::read_conversion_timeout_secs().saturating_add(15));

    let outcome = tokio::select! {
      res = result_rx => {
        match res {
          Ok(inner) => inner,
          Err(_) => {
            manager.mark_peer_unreachable(&peer.node_id);
            Err(ConversionError::ComUnavailable(format!(
              "反向连接节点 {} 在回传结果前断开",
              peer.node_name
            )))
          }
        }
      }
      dead_msg = monitor_pull_worker_liveness(&active, liveness_interval, &peer.node_name) => {
        manager.mark_peer_unreachable(&peer.node_id);
        Err(ConversionError::ComUnavailable(dead_msg))
      }
      _ = tokio::time::sleep(max_timeout) => {
        active.cancelled.store(true, Ordering::Release);
        manager.record_peer_outcome(&peer.node_id, false, None);
        Err(ConversionError::Timeout(max_timeout.as_secs()))
      }
      _ = wait_for_cancel(job.cancel.clone()) => {
        active.cancelled.store(true, Ordering::Release);
        Err(ConversionError::Cancelled)
      }
    };

    match outcome {
      Ok(completed) => {
        completed.temp_path.persist(&job.output_path).map_err(|e| {
          ConversionError::Io(e.error)
        })?;
        let rtt_sample = started.elapsed().as_millis().min(50) as u64;
        manager.record_peer_outcome(&peer.node_id, true, Some(rtt_sample));
        Ok(PeerAttemptOutcome::Success(RoutedConversionOutput {
          output_path: job.output_path.clone(),
          file_size: completed.file_size,
          duration_ms: completed.duration_ms,
          executed_by: format!("{} (反向连接)", peer.node_name),
        }))
      }
      Err(err) => {
        if super::types::is_retriable_on_peer(&err) {
          manager.record_peer_outcome(&peer.node_id, false, None);
        }
        Err(err)
      }
    }
  }
}

async fn monitor_pull_worker_liveness(
  active: &ActivePullJob,
  interval: Duration,
  peer_name: &str,
) -> String {
  let mut tick = tokio::time::interval(interval.max(Duration::from_millis(20)));
  tick.tick().await;
  let max_silence = interval.saturating_mul(3).max(Duration::from_millis(120));
  loop {
    tick.tick().await;
    let elapsed = Instant::now().duration_since(*active.last_heartbeat.read());
    if elapsed > max_silence {
      return format!(
        "反向连接节点 {} 在转换期间心跳超时（疑似断电或断网），已中断等待并自动重路由",
        peer_name
      );
    }
  }
}

async fn wait_for_cancel(cancel: Option<Arc<AtomicBool>>) {
  match cancel {
    Some(flag) => {
      let mut tick = tokio::time::interval(Duration::from_millis(150));
      loop {
        tick.tick().await;
        if flag.load(Ordering::SeqCst) {
          return;
        }
      }
    }
    None => futures_util::future::pending::<()>().await,
  }
}

pub fn build_worker_hub_router(manager: Arc<ClusterManager>) -> Router {
  Router::new()
    .route("/poll", post(worker_poll))
    .route("/jobs/:job_id/input", get(worker_download_input))
    .route("/jobs/:job_id/heartbeat", post(worker_job_heartbeat))
    .route("/jobs/:job_id/result", post(worker_upload_result))
    .layer(middleware::from_fn_with_state(
      Arc::clone(&manager),
      worker_hmac_guard,
    ))
    .layer(DefaultBodyLimit::max(MAX_BODY_SIZE))
    .with_state(manager)
}

async fn worker_hmac_guard(
  State(manager): State<Arc<ClusterManager>>,
  mut req: Request,
  next: Next,
) -> Response {
  let secret = match manager.worker_secret() {
    Ok(secret) => secret,
    Err(message) => return worker_err(StatusCode::SERVICE_UNAVAILABLE, "worker_secret_required", message),
  };
  let headers = req.headers();
  let self_id = manager.node_id();
  let Some(origin) = headers
    .get(HDR_ORIGIN_NODE)
    .and_then(|v| v.to_str().ok())
    .map(str::trim)
    .filter(|id| !id.is_empty())
  else {
    return worker_err(StatusCode::BAD_REQUEST, "missing_origin", "缺少反向节点身份头");
  };
  if origin == self_id {
    return worker_err(
      StatusCode::BAD_REQUEST,
      "loop_detected",
      "不能将当前网关节点自身注册为反向连接节点",
    );
  }

  let scope = format!("WORKER:{}:{}", req.method().as_str(), req.uri().path());
  let now = Utc::now().timestamp();
  let ts = headers
    .get(HDR_TIMESTAMP)
    .and_then(|v| v.to_str().ok())
    .and_then(|s| s.parse::<i64>().ok());
  let nonce = headers
    .get(HDR_NONCE)
    .and_then(|v| v.to_str().ok())
    .and_then(|s| Uuid::parse_str(s).ok());
  let sig = headers.get(HDR_SIGNATURE).and_then(|v| v.to_str().ok());
  let (Some(timestamp), Some(nonce)) = (ts, nonce) else {
    return worker_err(
      StatusCode::UNAUTHORIZED,
      "unauthorized_worker",
      "反向节点签名缺少时间戳或 Nonce",
    );
  };
  let challenge = Challenge {
    origin: origin.to_owned(),
    scope,
    timestamp,
    nonce,
  };
  if !challenge.verify(&secret, sig, now, &manager.replay_cache) {
    return worker_err(
      StatusCode::UNAUTHORIZED,
      "unauthorized_worker",
      "反向节点集群口令校验未通过或请求已重放",
    );
  }
  req.extensions_mut().insert((challenge, secret));

  next.run(req).await
}

async fn worker_poll(
  State(manager): State<Arc<ClusterManager>>,
  Extension(auth): WorkerAuth,
  Json(payload): Json<WorkerPollRequest>,
) -> Response {
  let origin = auth.0.origin.as_str();
  if origin != payload.snapshot.node_id {
    return worker_err(
      StatusCode::BAD_REQUEST,
      "origin_mismatch",
      "请求头节点 ID 与遥测快照不一致",
    );
  }

  let mut snap = payload.snapshot;
  snap.sharing_active = snap.word_available || snap.excel_available;
  let pull_addr = format!("{}{}", PULL_ADDR_PREFIX, snap.node_id);
  let worker_id = snap.node_id.clone();
  manager.upsert_peer_snapshot(pull_addr, snap, Some(5), "outbound_worker");

  let hub = manager.worker_hub();
  let wait_ms = payload.wait_ms.min(25_000);
  // A zero-duration poll verifies the handshake without claiming work.
  let assigned = if wait_ms == 0 {
    None
  } else {
    tokio::time::timeout(Duration::from_millis(wait_ms), async {
      loop {
        let changed = hub.queue_changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        if manager.cluster_secret().as_ref() != Some(&auth.1) {
          return None;
        }
        let next = hub.queued_assignments.get_mut(&worker_id).and_then(|mut q| q.pop_front());
        if let Some(assignment) = next {
          if let Ok(id) = Uuid::parse_str(&assignment.job_id) {
            if let Some(job) = hub.active_jobs.get(&id) {
              if !job.available_to_claim.swap(false, Ordering::AcqRel) { continue; }
              *job.last_heartbeat.write() = Instant::now();
              job.claimed_notify.notify_one();
              return Some(assignment);
            }
          }
          continue;
        }
        changed.await;
      }
    }).await.unwrap_or(None)
  };
  // 等待任务期间可能发生口令撤销或轮换，返回分配信息前再次确认。
  if manager.cluster_secret().as_ref() != Some(&auth.1) {
    return worker_err(StatusCode::UNAUTHORIZED, "unauthorized_worker", "集群口令已更改");
  }
  manager.touch_peer_liveness(&worker_id);

  signed_json(
    StatusCode::OK,
    WorkerPollResponse {
      gateway_node_id: manager.node_id(),
      gateway_node_name: manager.node_name(),
      assignment: assigned,
    },
    Some(&auth),
  )
}

async fn worker_download_input(
  State(manager): State<Arc<ClusterManager>>,
  AxumPath(job_id_raw): AxumPath<String>,
  Extension(auth): WorkerAuth,
) -> Response {
  let Ok(job_id) = Uuid::parse_str(&job_id_raw) else {
    return worker_err(StatusCode::BAD_REQUEST, "invalid_job_id", "无效的任务 ID");
  };
  let Some(job) = manager
    .worker_hub()
    .active_jobs
    .get(&job_id)
    .map(|e| Arc::clone(e.value()))
  else {
    return worker_err(StatusCode::NOT_FOUND, "job_not_found", "任务已过期或不存在");
  };

  let origin = auth.0.origin.as_str();
  if origin != job.worker_node_id {
    return worker_err(StatusCode::FORBIDDEN, "worker_mismatch", "非当前任务指派节点");
  }

  *job.last_heartbeat.write() = Instant::now();
  manager.touch_peer_liveness(origin);

  let file = match tokio::fs::File::open(&job.input_path).await {
    Ok(f) => f,
    Err(err) => {
      return worker_err(
        StatusCode::INTERNAL_SERVER_ERROR,
        "io_error",
        &err.to_string(),
      );
    }
  };

  let stream = futures_util::stream::try_unfold(file, |mut f| async move {
    let mut buf = vec![0u8; 64 * 1024];
    let n = f.read(&mut buf).await?;
    buf.truncate(n);
    Ok::<_, std::io::Error>((n > 0).then_some((buf, f)))
  });

  let mut resp = Response::new(Body::from_stream(stream));
  resp.headers_mut().insert(
    header::CONTENT_TYPE,
    HeaderValue::from_static("application/octet-stream"),
  );
  if let Ok(len_val) = HeaderValue::from_str(&job.file_size.to_string()) {
    resp.headers_mut().insert(header::CONTENT_LENGTH, len_val.clone());
    resp.headers_mut().insert(HDR_FILE_SIZE, len_val);
  }
  let _ = &job.original_name;
  resp
}

async fn worker_job_heartbeat(
  State(manager): State<Arc<ClusterManager>>,
  Extension(auth): WorkerAuth,
  AxumPath(job_id_raw): AxumPath<String>,
  Json(payload): Json<WorkerHeartbeatRequest>,
) -> Response {
  let Ok(job_id) = Uuid::parse_str(&job_id_raw) else {
    return worker_err(StatusCode::BAD_REQUEST, "invalid_job_id", "无效的任务 ID");
  };
  let origin = auth.0.origin.as_str();

  let mut snap = payload.snapshot;
  snap.sharing_active = snap.word_available || snap.excel_available;
  let pull_addr = format!("{}{}", PULL_ADDR_PREFIX, origin);
  if origin == snap.node_id {
    manager.upsert_peer_snapshot(pull_addr, snap, Some(5), "outbound_worker");
  }

  let Some(job) = manager
    .worker_hub()
    .active_jobs
    .get(&job_id)
    .map(|e| Arc::clone(e.value()))
  else {
    return signed_json(
      StatusCode::OK,
      WorkerHeartbeatResponse {
        ok: false,
        cancel_requested: true,
      },
      Some(&auth),
    );
  };

  if origin != job.worker_node_id {
    return worker_err(StatusCode::FORBIDDEN, "worker_mismatch", "非当前任务指派节点");
  }

  *job.last_heartbeat.write() = Instant::now();
  signed_json(
    StatusCode::OK,
    WorkerHeartbeatResponse {
      ok: true,
      cancel_requested: job.cancelled.load(Ordering::Acquire),
    },
    Some(&auth),
  )
}

async fn worker_upload_result(
  State(manager): State<Arc<ClusterManager>>,
  Extension(auth): WorkerAuth,
  AxumPath(job_id_raw): AxumPath<String>,
  req: Request,
) -> Response {
  let Ok(job_id) = Uuid::parse_str(&job_id_raw) else {
    return worker_err(StatusCode::BAD_REQUEST, "invalid_job_id", "无效的任务 ID");
  };
  let Some(job) = manager
    .worker_hub()
    .active_jobs
    .get(&job_id)
    .map(|e| Arc::clone(e.value()))
  else {
    return worker_err(StatusCode::NOT_FOUND, "job_not_found", "任务已结束或超时重路由");
  };

  let headers = req.headers().clone();
  let origin = auth.0.origin.as_str();
  if origin != job.worker_node_id {
    return worker_err(StatusCode::FORBIDDEN, "worker_mismatch", "非当前任务指派节点");
  }
  manager.touch_peer_liveness(origin);

  let status_hdr = headers
    .get(HDR_WORKER_STATUS)
    .and_then(|v| v.to_str().ok())
    .unwrap_or("ok");

  if status_hdr != "ok" {
    let code = headers
      .get(HDR_ERROR_CODE)
      .and_then(|v| v.to_str().ok())
      .unwrap_or("unknown")
      .to_string();
    let bytes = axum::body::to_bytes(req.into_body(), 64 * 1024)
      .await
      .unwrap_or_default();
    let msg = String::from_utf8_lossy(&bytes).to_string();
    let mapped = map_worker_error(&code, &msg);
    if let Some(tx) = job.result_tx.lock().take() {
      let _ = tx.send(Err(mapped));
    }
    return signed_json(
      StatusCode::OK,
      serde_json::json!({ "accepted": true }),
      Some(&auth),
    );
  }

  let expected_len = headers
    .get(HDR_FILE_SIZE)
    .and_then(|v| v.to_str().ok())
    .and_then(|s| s.parse::<u64>().ok());
  let duration_ms = headers
    .get(HDR_DURATION_MS)
    .and_then(|v| v.to_str().ok())
    .and_then(|s| s.parse::<u128>().ok())
    .unwrap_or(10);

  let temp_res = tempfile::Builder::new()
    .prefix(".alexpdf-pull-")
    .suffix(".pdf")
    .tempfile_in(&job.output_parent);
  let (std_file, temp_path) = match temp_res {
    Ok(f) => f.into_parts(),
    Err(err) => {
      return worker_err(
        StatusCode::INTERNAL_SERVER_ERROR,
        "io_error",
        &err.to_string(),
      );
    }
  };
  let mut out_file = tokio::fs::File::from_std(std_file);
  let mut body_stream = req.into_body().into_data_stream();
  let chunk_timeout = manager.stream_chunk_timeout();
  let mut written = 0u64;

  loop {
    let next = tokio::time::timeout(chunk_timeout, body_stream.next()).await;
    let chunk = match next {
      Ok(Some(Ok(c))) => c,
      Ok(Some(Err(err))) => {
        if let Some(tx) = job.result_tx.lock().take() {
          let _ = tx.send(Err(ConversionError::ComUnavailable(format!(
            "读取反向节点 PDF 流中断: {}",
            err
          ))));
        }
        return worker_err(StatusCode::BAD_REQUEST, "stream_broken", &err.to_string());
      }
      Ok(None) => break,
      Err(_) => {
        if let Some(tx) = job.result_tx.lock().take() {
          let _ = tx.send(Err(ConversionError::ComUnavailable(
            "反向节点回传 PDF 流分块超时".to_string(),
          )));
        }
        return worker_err(StatusCode::REQUEST_TIMEOUT, "stream_timeout", "分块读取超时");
      }
    };

    written += chunk.len() as u64;
    if written > MAX_FILE_SIZE as u64 {
      return worker_err(StatusCode::PAYLOAD_TOO_LARGE, "file_too_large", "产物超过大小上限");
    }
    if let Err(err) = out_file.write_all(&chunk).await {
      return worker_err(StatusCode::INTERNAL_SERVER_ERROR, "io_error", &err.to_string());
    }
    *job.last_heartbeat.write() = Instant::now();
  }

  let _ = out_file.flush().await;
  drop(out_file);

  if let Some(exp) = expected_len {
    if written != exp {
      if let Some(tx) = job.result_tx.lock().take() {
        let _ = tx.send(Err(ConversionError::ComUnavailable(format!(
          "反向节点回传 PDF 字节不完整（预期 {}，实收 {}）",
          exp, written
        ))));
      }
      return worker_err(StatusCode::BAD_REQUEST, "incomplete_pdf", "PDF 长度不匹配");
    }
  }

  if let Err(reason) = verify_pdf_header_and_eof(&temp_path).await {
    if let Some(tx) = job.result_tx.lock().take() {
      let _ = tx.send(Err(ConversionError::ComUnavailable(reason.clone())));
    }
    return worker_err(StatusCode::BAD_REQUEST, "corrupted_pdf", &reason);
  }

  if let Some(tx) = job.result_tx.lock().take() {
    let _ = tx.send(Ok(PullCompletedFile {
      temp_path,
      file_size: written,
      duration_ms,
    }));
  }

  signed_json(
    StatusCode::OK,
    serde_json::json!({ "accepted": true, "bytes": written }),
    Some(&auth),
  )
}

async fn verify_pdf_header_and_eof(path: &std::path::Path) -> Result<(), String> {
  let mut file = tokio::fs::File::open(path)
    .await
    .map_err(|e| format!("打开校验文件失败: {}", e))?;
  let len = file
    .metadata()
    .await
    .map_err(|e| format!("读取元数据失败: {}", e))?
    .len();
  if len < 16 {
    return Err("回传产物过小，不是完整 PDF".to_string());
  }
  let mut head = [0u8; 5];
  file
    .read_exact(&mut head)
    .await
    .map_err(|e| format!("读取头部失败: {}", e))?;
  if &head != b"%PDF-" {
    return Err("回传产物缺少 %PDF- 头部".to_string());
  }
  let tail_len = len.min(1024) as usize;
  file
    .seek(std::io::SeekFrom::End(-(tail_len as i64)))
    .await
    .map_err(|e| format!("定位尾部失败: {}", e))?;
  let mut tail = vec![0u8; tail_len];
  file
    .read_exact(&mut tail)
    .await
    .map_err(|e| format!("读取尾部失败: {}", e))?;
  if !tail.windows(5).any(|w| w == b"%%EOF") {
    return Err("回传产物缺少 %%EOF 结束标记".to_string());
  }
  Ok(())
}

fn map_worker_error(code: &str, msg: &str) -> ConversionError {
  match code {
    "password_protected" => ConversionError::PasswordProtected(msg.to_string()),
    "file_corrupted" => ConversionError::FileCorrupted(msg.to_string()),
    "unsupported_format" => ConversionError::UnsupportedFormat(msg.to_string()),
    "cancelled" => ConversionError::Cancelled,
    "timeout" => ConversionError::Timeout(0),
    "com_unavailable" => ConversionError::ComUnavailable(msg.to_string()),
    _ => ConversionError::ExportFailed(msg.to_string()),
  }
}

fn worker_err(status: StatusCode, code: &str, message: &str) -> Response {
  (
    status,
    Json(serde_json::json!({
      "success": false,
      "error_code": code,
      "message": message,
    })),
  )
    .into_response()
}
