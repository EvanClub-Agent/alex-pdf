//! 专用局域网协同平面 Axum 服务（默认 `0.0.0.0:24569`），支持热启停。
//!
//! 关键防环约束：`/peer/v1/convert` 仅构造 `PeerDelegatedJob` 并直接调用本机执行器，
//! 严禁调用 `ClusterRouter`，且强制校验 `X-AlexPDF-Hop-Budget == 0` 与 `Visited` 集合不含本机。

use std::net::SocketAddr;
use std::sync::Arc;

use axum::{
  body::Body,
  extract::{ConnectInfo, DefaultBodyLimit, Multipart, Request, State},
  http::{header, HeaderMap, HeaderValue, StatusCode},
  middleware::{self, Next},
  response::{IntoResponse, Response},
  routing::{get, post},
  Json, Router,
};
use chrono::Utc;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tracing::{info, warn};
use uuid::Uuid;

use crate::http_server::{MAX_BODY_SIZE, MAX_FILE_SIZE};
use crate::wps_com::types::DocumentKind;

use super::auth::{signed_json, Challenge};
use axum::Extension;
type PeerAuth = Extension<(Challenge, String)>;
use super::reachability::{execute_callback_probe, VerifyInboundRequest};
use super::types::{
  AdmitRequest, AdmitResponse, PeerDelegatedJob, HDR_DURATION_MS, HDR_ERROR_CODE, HDR_EXECUTED_BY,
  HDR_FILE_SIZE, HDR_HOP_BUDGET, HDR_LEASE_ID, HDR_NONCE, HDR_ORIGIN_NODE, HDR_SIGNATURE, HDR_TIMESTAMP,
  HDR_VISITED_NODES,
};
use super::ClusterManager;

pub fn build_peer_router(manager: Arc<ClusterManager>) -> Router {
  Router::new()
    .route("/peer/v1/ping", get(peer_ping))
    .route("/peer/v1/status", get(peer_status))
    .route("/peer/v1/admit", post(peer_admit))
    .route("/peer/v1/convert", post(peer_convert))
    .route("/peer/v1/verify-inbound", post(peer_verify_inbound))
    .layer(middleware::from_fn_with_state(
      Arc::clone(&manager),
      peer_auth_and_loop_guard,
    ))
    .layer(DefaultBodyLimit::max(MAX_BODY_SIZE))
    .with_state(manager)
}

pub async fn run_peer_http_server(
  listener: TcpListener,
  manager: Arc<ClusterManager>,
  mut shutdown: watch::Receiver<bool>,
) {
  let local_addr = listener.local_addr().ok();
  info!("cluster peer server listening on {:?}", local_addr);
  let app = build_peer_router(manager);
  let graceful = axum::serve(
    listener,
    app.into_make_service_with_connect_info::<SocketAddr>(),
  )
  .with_graceful_shutdown(async move {
    while !*shutdown.borrow() {
      if shutdown.changed().await.is_err() {
        break;
      }
    }
  });
  if let Err(err) = graceful.await {
    warn!("cluster peer server exited with error: {}", err);
  }
}

pub async fn bind_peer_listener(
  bind_host: &str,
  port: u16,
) -> std::io::Result<(TcpListener, SocketAddr)> {
  let listener = TcpListener::bind((bind_host, port)).await?;
  let addr = listener.local_addr()?;
  Ok((listener, addr))
}

async fn peer_auth_and_loop_guard(
  State(manager): State<Arc<ClusterManager>>,
  mut req: Request,
  next: Next,
) -> Response {
  let headers = req.headers();
  let self_id = manager.node_id();

  // 防自环校验 1：发起端或已访问轨迹集合中包含本机 node_id 时立即拦截。
  let origin = headers
    .get(HDR_ORIGIN_NODE)
    .and_then(|v| v.to_str().ok())
    .unwrap_or("");
  if !origin.is_empty() && origin == self_id {
    return (
      StatusCode::BAD_REQUEST,
      Json(serde_json::json!({
        "success": false,
        "error_code": "loop_detected",
        "message": "检测到自环调用（Origin 等于当前节点 ID），已拦截",
      })),
    )
      .into_response();
  }

  if let Some(visited_raw) = headers.get(HDR_VISITED_NODES).and_then(|v| v.to_str().ok()) {
    if visited_raw
      .split(',')
      .map(str::trim)
      .any(|id| !id.is_empty() && id == self_id)
    {
      return (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({
          "success": false,
          "error_code": "loop_detected",
          "message": "检测到路由环路（Visited 集合已包含当前节点），已拦截",
        })),
      )
        .into_response();
    }
  }

  // HMAC 集群口令校验（配置了 cluster_secret 时强制生效）。
  let scope = format!("{}:{}", req.method().as_str(), req.uri().path());
  let now = Utc::now().timestamp();
  let ts = headers
    .get(HDR_TIMESTAMP)
    .and_then(|v| v.to_str().ok())
    .and_then(|s| s.parse::<i64>().ok());
  let sig = headers.get(HDR_SIGNATURE).and_then(|v| v.to_str().ok());
  let secret = manager.cluster_secret();

  if let Some(secret) = secret {
    let nonce = headers
      .get(HDR_NONCE)
      .and_then(|v| v.to_str().ok())
      .and_then(|s| Uuid::parse_str(s).ok());
    let (Some(timestamp), Some(nonce)) = (ts, nonce) else {
      return peer_err(
        StatusCode::UNAUTHORIZED,
        "unauthorized_peer",
        "签名缺少时间戳或一次性标识",
      );
    };
    let challenge = Challenge {
      origin: origin.to_owned(),
      scope,
      timestamp,
      nonce,
    };
    if origin.is_empty() || !challenge.verify(&secret, sig, now, &manager.replay_cache) {
      return peer_err(
        StatusCode::UNAUTHORIZED,
        "unauthorized_peer",
        "节点签名无效、已使用或已过期",
      );
    }
    req.extensions_mut().insert((challenge, secret));
  }

  next.run(req).await
}

async fn peer_ping(State(manager): State<Arc<ClusterManager>>) -> impl IntoResponse {
  Json(serde_json::json!({
    "ok": true,
    "node_id": manager.node_id(),
    "node_name": manager.node_name(),
    "sharing_active": manager.is_sharing_active(),
  }))
}

async fn peer_status(State(manager): State<Arc<ClusterManager>>, auth: Option<PeerAuth>) -> Response {
  signed_json(
    StatusCode::OK,
    manager.local_telemetry_snapshot(),
    auth.as_ref().map(|e| &e.0),
  )
}

async fn peer_verify_inbound(
  State(manager): State<Arc<ClusterManager>>,
  ConnectInfo(caller_addr): ConnectInfo<SocketAddr>,
  auth: Option<PeerAuth>,
  Json(payload): Json<VerifyInboundRequest>,
) -> Response {
  let report = execute_callback_probe(&manager, caller_addr, &payload).await;
  signed_json(StatusCode::OK, report, auth.as_ref().map(|e| &e.0))
}

async fn peer_admit(
  State(manager): State<Arc<ClusterManager>>,
  auth: Option<PeerAuth>,
  headers: HeaderMap,
  Json(payload): Json<AdmitRequest>,
) -> Response {
  let reply = |status, lease: Option<Uuid>, reason: Option<&str>| {
    signed_json(
      status,
      AdmitResponse {
        accepted: lease.is_some(),
        lease_id: lease.map(|id| id.to_string()),
        engine: payload.engine,
        reason: reason.map(str::to_owned),
        snapshot: manager.local_telemetry_snapshot(),
      },
      auth.as_ref().map(|e| &e.0),
    )
  };
  let kind = match payload.kind.as_str() {
    "word" => DocumentKind::Word,
    "excel" => DocumentKind::Excel,
    ext => match DocumentKind::from_extension(ext) {
      Some(kind) => kind,
      None => return reply(StatusCode::BAD_REQUEST, None, Some("不支持的文档类型")),
    },
  };
  if payload.file_size > MAX_FILE_SIZE as u64 {
    return reply(StatusCode::PAYLOAD_TOO_LARGE, None, Some("文件过大"));
  }
  if !manager.is_sharing_active()
    || !manager.supports_local_kind(kind)
    || !manager.may_support_local_kind(kind, payload.engine)
  {
    return reply(
      StatusCode::SERVICE_UNAVAILABLE,
      None,
      Some("节点无法使用请求的引擎"),
    );
  }
  let Some(origin) = headers
    .get(HDR_ORIGIN_NODE)
    .and_then(|v| v.to_str().ok())
    .filter(|s| !s.is_empty())
  else {
    return reply(StatusCode::BAD_REQUEST, None, Some("缺少发起节点"));
  };
  let terms = super::metrics::LeaseTerms {
    origin: origin.to_owned(),
    kind,
    engine: payload.engine,
    size: payload.file_size,
  };
  let cap = manager.config.read().max_shared_queue;
  match manager.leases.try_acquire(&manager.metrics, cap, terms) {
    Some(id) => reply(StatusCode::OK, Some(id), None),
    None => reply(StatusCode::TOO_MANY_REQUESTS, None, Some("节点队列已满")),
  }
}

async fn peer_convert(
  State(manager): State<Arc<ClusterManager>>,
  headers: HeaderMap,
  mut multipart: Multipart,
) -> Response {
  // 防环校验 2：远端执行接口强制要求 Hop-Budget == 0，拒绝任何多跳级联请求。
  let hop_budget = headers.get(HDR_HOP_BUDGET).and_then(|v| v.to_str().ok());
  if hop_budget != Some("0") {
    return peer_err(
      StatusCode::BAD_REQUEST,
      "hop_budget_exceeded",
      "Peer 执行节点仅接受 Hop-Budget=0 的一跳直连任务",
    );
  }

  if !manager.is_sharing_active() {
    return peer_err(
      StatusCode::SERVICE_UNAVAILABLE,
      "sharing_disabled",
      "当前节点已关闭算力共享",
    );
  }
  let cap = manager.config.read().max_shared_queue;
  let (queue, terms) = if let Some(raw) = headers.get(HDR_LEASE_ID) {
    let id = raw.to_str().ok().and_then(|s| Uuid::parse_str(s).ok());
    let origin = headers.get(HDR_ORIGIN_NODE).and_then(|v| v.to_str().ok());
    let claimed = id
      .zip(origin)
      .and_then(|(id, origin)| manager.leases.consume(&manager.metrics, id, origin));
    match claimed {
      Some((queue, terms)) => (queue, Some(terms)),
      None => return peer_err(StatusCode::CONFLICT, "invalid_lease", "租约无效或已过期"),
    }
  } else {
    // Direct clients without a prior admission reserve the same capacity atomically.
    match manager.metrics.try_enter_queue(cap) {
      Some(queue) => (queue, None),
      None => return peer_err(StatusCode::TOO_MANY_REQUESTS, "node_busy", "节点队列已满"),
    }
  };

  let root = std::env::temp_dir().join("alexpdf-peer-work");
  if let Err(err) = tokio::fs::create_dir_all(&root).await {
    return peer_err(StatusCode::INTERNAL_SERVER_ERROR, "io_error", &err.to_string());
  }
  let temp_dir = match tempfile::tempdir_in(root) {
    Ok(dir) => dir,
    Err(err) => return peer_err(StatusCode::INTERNAL_SERVER_ERROR, "io_error", &err.to_string()),
  };
  let (input_path, kind) = loop {
    let mut field = match multipart.next_field().await {
      Ok(Some(field)) => field,
      Ok(None) => return peer_err(StatusCode::BAD_REQUEST, "missing_file", "缺少上传文件字段"),
      Err(err) => return peer_err(StatusCode::BAD_REQUEST, "upload_failed", &err.to_string()),
    };
    if field.name() != Some("file") {
      continue;
    }
    let Some(raw_name) = field.file_name() else {
      return peer_err(StatusCode::BAD_REQUEST, "missing_name", "缺少文件名");
    };
    let ext = std::path::Path::new(raw_name)
      .extension()
      .and_then(|e| e.to_str())
      .unwrap_or("")
      .to_ascii_lowercase();
    let Some(kind) = DocumentKind::from_extension(&ext) else {
      return peer_err(StatusCode::BAD_REQUEST, "unsupported_format", "不支持的文件格式");
    };
    if !manager.supports_local_kind(kind) {
      return peer_err(
        StatusCode::SERVICE_UNAVAILABLE,
        "com_unavailable",
        "当前节点不支持该文档类型的转换引擎",
      );
    }

    if terms.as_ref().is_some_and(|t| t.kind != kind) {
      return peer_err(StatusCode::BAD_REQUEST, "lease_mismatch", "上传类型与租约不符");
    }
    let path = temp_dir.path().join(format!("input.{}", ext));
    let mut out = match tokio::fs::File::create(&path).await {
      Ok(f) => f,
      Err(err) => return peer_err(StatusCode::INTERNAL_SERVER_ERROR, "io_error", &err.to_string()),
    };
    let mut size = 0usize;
    loop {
      let chunk = match field.chunk().await {
        Ok(Some(chunk)) => chunk,
        Ok(None) => break,
        Err(err) => return peer_err(StatusCode::BAD_REQUEST, "upload_failed", &err.to_string()),
      };
      size += chunk.len();
      if size > MAX_FILE_SIZE {
        return peer_err(StatusCode::PAYLOAD_TOO_LARGE, "file_too_large", "文件过大");
      }
      if let Err(err) = out.write_all(&chunk).await {
        return peer_err(StatusCode::INTERNAL_SERVER_ERROR, "io_error", &err.to_string());
      }
    }
    if let Err(err) = out.flush().await {
      return peer_err(StatusCode::INTERNAL_SERVER_ERROR, "io_error", &err.to_string());
    }
    if terms.as_ref().is_some_and(|t| t.size != size as u64) {
      return peer_err(StatusCode::BAD_REQUEST, "lease_mismatch", "上传长度与租约不符");
    }
    break (path, kind);
  };
  let output_path = temp_dir.path().join("output.pdf");
  let job = PeerDelegatedJob {
    kind,
    engine: terms.and_then(|t| t.engine),
    input_path: input_path.clone(),
    output_path: output_path.clone(),
  };

  let conversion = manager.execute_peer_delegated_job(job, queue).await;
  let _ = tokio::fs::remove_file(&input_path).await;

  match conversion {
    Ok(res) => {
      // 将生成的临时 PDF 以异步分块流传回发起端，传完后自动删除本机临时产物，零内存堆积。
      // 同时写入精确字节长度头，便于发起端识别回传中途断电导致的半截残损 PDF。
      let file = match tokio::fs::File::open(&res.output).await {
        Ok(f) => f,
        Err(err) => {
          return peer_err(StatusCode::INTERNAL_SERVER_ERROR, "io_error", &err.to_string());
        }
      };
      let actual_len = file.metadata().await.map(|m| m.len()).unwrap_or(res.file_size);
      let stream = stream_file_and_delete(file, temp_dir);
      let mut resp = Response::new(Body::from_stream(stream));
      let headers_mut = resp.headers_mut();
      headers_mut.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/pdf"));
      if let Ok(len_val) = HeaderValue::from_str(&actual_len.to_string()) {
        headers_mut.insert(header::CONTENT_LENGTH, len_val.clone());
        headers_mut.insert(HDR_FILE_SIZE, len_val);
      }
      if let Ok(v) = HeaderValue::from_str(&res.duration_ms.to_string()) {
        headers_mut.insert(HDR_DURATION_MS, v);
      }
      if let Ok(v) = HeaderValue::from_str(&manager.node_name()) {
        headers_mut.insert(HDR_EXECUTED_BY, v);
      }
      resp
    }
    Err(err) => {
      let status = if matches!(
        err,
        crate::wps_com::types::ConversionError::PasswordProtected(_)
          | crate::wps_com::types::ConversionError::FileCorrupted(_)
          | crate::wps_com::types::ConversionError::UnsupportedFormat(_)
      ) {
        StatusCode::UNPROCESSABLE_ENTITY
      } else {
        StatusCode::INTERNAL_SERVER_ERROR
      };
      peer_err(status, err.code(), &err.to_string())
    }
  }
}

fn stream_file_and_delete(
  file: tokio::fs::File,
  dir: tempfile::TempDir,
) -> impl futures_util::Stream<Item = Result<Vec<u8>, std::io::Error>> + Send {
  use tokio::io::AsyncReadExt;
  // Drop closes the file before deleting its directory, even if HTTP stops polling after Content-Length.
  futures_util::stream::try_unfold((file, dir), |(mut file, dir)| async move {
    let mut buf = vec![0; 64 * 1024];
    let n = file.read(&mut buf).await?;
    buf.truncate(n);
    Ok((n != 0).then_some((buf, (file, dir))))
  })
}

fn peer_err(status: StatusCode, code: &str, message: &str) -> Response {
  let mut resp = (
    status,
    Json(serde_json::json!({
      "success": false,
      "error_code": code,
      "message": message,
    })),
  )
    .into_response();
  if let Ok(val) = HeaderValue::from_str(code) {
    resp.headers_mut().insert(HDR_ERROR_CODE, val);
  }
  resp
}

#[cfg(test)]
mod tests {
  use super::*;
  use futures_util::StreamExt;

  #[tokio::test]
  async fn dropping_response_after_one_chunk_removes_work_directory() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("output.pdf");
    std::fs::write(&path, vec![b'x'; 128 * 1024]).unwrap();
    let file = tokio::fs::File::open(&path).await.unwrap();
    let mut stream = Box::pin(stream_file_and_delete(file, dir));
    assert_eq!(stream.next().await.unwrap().unwrap().len(), 64 * 1024);
    drop(stream);
    assert!(!path.parent().unwrap().exists());
  }
}
