//! 员工端零入站端口反向连接（Worker Pull）客户端循环。
//!
//! 特点：
//! - 无需监听任何本地 TCP/UDP 端口，彻底规避 Windows 防火墙弹窗与受限员工账号权限问题。
//! - 支持跨楼层子网 / VLAN 主动连接网关节点领任务，本机执行 `PeerDelegatedJob` 后流式回传 PDF。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use reqwest::Body;
use tokio::io::AsyncWriteExt;
use tokio::sync::watch;
use tokio_util_stream_compat::file_stream;
use tracing::{debug, info, warn};

use crate::gateway::DEFAULT_GATEWAY_PORT;
use crate::http_server::MAX_FILE_SIZE;
use crate::wps_com::types::ConversionError;

use super::auth::Challenge;
use super::types::{
  PeerDelegatedJob, HDR_DURATION_MS, HDR_ERROR_CODE, HDR_FILE_SIZE,
};
use super::worker_hub::{
  WorkerHeartbeatRequest, WorkerHeartbeatResponse, WorkerJobAssignment, WorkerPollRequest,
  WorkerPollResponse, HDR_WORKER_STATUS,
};
use super::ClusterManager;

mod tokio_util_stream_compat {
  use tokio::io::AsyncReadExt;

  pub fn file_stream(
    file: tokio::fs::File,
  ) -> impl futures_util::Stream<Item = Result<Vec<u8>, std::io::Error>> + Send + Sync + 'static {
    futures_util::stream::try_unfold(file, |mut f| async move {
      let mut buf = vec![0u8; 64 * 1024];
      let n = f.read(&mut buf).await?;
      buf.truncate(n);
      Ok((n > 0).then_some((buf, f)))
    })
  }
}

/// 标准化用户输入的网关地址（支持 `192.168.1.10`、`192.168.1.10:24570` 或完整 `http://...`）。
pub fn normalize_gateway_url(raw: &str) -> Option<String> {
  let trimmed = raw.trim().trim_end_matches('/');
  if trimmed.is_empty() {
    return None;
  }
  let with_scheme = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
    trimmed.to_string()
  } else {
    format!("http://{}", trimmed)
  };
  let mut parsed = reqwest::Url::parse(&with_scheme).ok()?;
  if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
    return None;
  }
  if parsed.port().is_none() && !trimmed.split("//").last().unwrap_or("").contains(':') {
    let _ = parsed.set_port(Some(DEFAULT_GATEWAY_PORT));
  }
  parsed.set_path("");
  parsed.set_query(None);
  parsed.set_fragment(None);
  Some(parsed.as_str().trim_end_matches('/').to_string())
}

/// 开启反向连接前先做一次零等待握手探测，立即校验网关可达性与集群口令双向匹配。
pub(super) async fn probe_gateway_handshake(
  manager: &ClusterManager,
  gateway_url: &str,
  secret: &str,
) -> Result<WorkerPollResponse, String> {
  let mut snap = manager.local_telemetry_snapshot();
  snap.sharing_active = true;

  let challenge = Challenge::new(manager.node_id(), "WORKER:POST:/poll");
  let url = format!("{}/api/gateway/worker/poll", gateway_url);
  let req = manager
    .http_client()
    .post(&url)
    .timeout(Duration::from_millis(3_500))
    .json(&WorkerPollRequest {
      snapshot: snap,
      wait_ms: 0,
    });
  let req = challenge.authorize(req, Some(secret));

  let resp = req
    .send()
    .await
    .map_err(|e| format!("无法连接到网关 {}（请确认网关模式已开启且网络可达）: {}", gateway_url, e))?;

  if !resp.status().is_success() {
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    return Err(format!("网关握手被拒绝 (HTTP {}): {}", status, body));
  }

  let parsed = challenge
    .read_json::<WorkerPollResponse>(resp, Some(secret))
    .await
    .map_err(|e| format!("网关响应双向鉴权未通过: {}", e))?;

  if parsed.gateway_node_id == manager.node_id() {
    return Err("不能将当前机器自身作为反向连接网关目标".to_string());
  }

  Ok(parsed)
}

pub async fn run_outbound_worker_loop(
  manager: Arc<ClusterManager>,
  gateway_url: String,
  mut shutdown: watch::Receiver<bool>,
) {
  info!(
    "outbound pull worker started -> gateway {}",
    gateway_url
  );
  let mut consecutive_errors = 0u32;

  loop {
    if *shutdown.borrow() {
      break;
    }

    let cap = manager.max_shared_queue();
    let mut snap = manager.local_telemetry_snapshot();
    snap.sharing_active = snap.word_available || snap.excel_available;

    // 若本机队列已满，短暂让出后再轮询，避免超额领单
    if snap.current_load() >= cap.max(1) {
      tokio::select! {
        _ = shutdown.changed() => break,
        _ = tokio::time::sleep(Duration::from_millis(250)) => continue,
      }
    }

    let poll_wait_ms = (manager.liveness_interval().as_millis() as u64)
      .saturating_mul(6)
      .clamp(400, 15_000);
    let Ok(secret) = manager.worker_secret() else { break };
    let challenge = Challenge::new(manager.node_id(), "WORKER:POST:/poll");
    let url = format!("{}/api/gateway/worker/poll", gateway_url);

    let req = manager
      .http_client()
      .post(&url)
      .timeout(Duration::from_millis(poll_wait_ms + 5_000))
      .json(&WorkerPollRequest {
        snapshot: snap,
        wait_ms: poll_wait_ms,
      });
    let req = challenge.authorize(req, Some(&secret));

    let poll_res = tokio::select! {
      _ = shutdown.changed() => break,
      res = req.send() => res,
    };

    let resp = match poll_res {
      Ok(r) if r.status().is_success() => r,
      Ok(r) => {
        consecutive_errors = consecutive_errors.saturating_add(1);
        warn!(
          "outbound worker poll rejected by gateway {}: HTTP {}",
          gateway_url,
          r.status()
        );
        manager.set_worker_connected(false);
        let backoff = backoff_duration(consecutive_errors);
        tokio::select! {
          _ = shutdown.changed() => break,
          _ = tokio::time::sleep(backoff) => continue,
        }
      }
      Err(err) => {
        consecutive_errors = consecutive_errors.saturating_add(1);
        debug!("outbound worker poll error ({}): {}", gateway_url, err);
        manager.set_worker_connected(false);
        let backoff = backoff_duration(consecutive_errors);
        tokio::select! {
          _ = shutdown.changed() => break,
          _ = tokio::time::sleep(backoff) => continue,
        }
      }
    };

    let poll_body = match challenge
      .read_json::<WorkerPollResponse>(resp, Some(&secret))
      .await
    {
      Ok(b) => b,
      Err(err) => {
        consecutive_errors = consecutive_errors.saturating_add(1);
        warn!("outbound worker poll signature invalid: {}", err);
        manager.set_worker_connected(false);
        tokio::select! {
          _ = shutdown.changed() => break,
          _ = tokio::time::sleep(backoff_duration(consecutive_errors)) => continue,
        }
      }
    };

    // 轮询发出后可能已停用或轮换口令。旧会话不能再接单。
    if *shutdown.borrow() {
      break;
    }
    if manager.cluster_secret().as_ref() != Some(&secret) {
      continue;
    }
    consecutive_errors = 0;
    manager.set_worker_connected(true);

    let Some(assignment) = poll_body.assignment else {
      continue;
    };

    // 在独立协程执行单文件拉取+转换+回传，并将主停止信号传入，停用或断电模拟时一并终止在途心跳
    let mgr_exec = Arc::clone(&manager);
    let gw_exec = gateway_url.clone();
    let job_shutdown = shutdown.clone();
    tokio::spawn(async move {
      if let Err(err) = execute_assigned_pull_job(&mgr_exec, &gw_exec, assignment, job_shutdown).await {
        warn!("outbound pull job execution error: {}", err);
      }
    });
  }

  if !*shutdown.borrow() { manager.set_worker_connected(false); }
  info!("outbound pull worker stopped");
}

fn backoff_duration(errors: u32) -> Duration {
  let ms = match errors {
    0 | 1 => 300,
    2 => 800,
    3 => 1_500,
    _ => 3_000,
  };
  Duration::from_millis(ms)
}

async fn execute_assigned_pull_job(
  manager: &Arc<ClusterManager>,
  gateway_url: &str,
  assignment: WorkerJobAssignment,
  mut worker_shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
  let cap = manager.max_shared_queue();
  let Some(queue_guard) = manager.metrics().try_enter_queue(cap) else {
    report_worker_error(
      manager,
      gateway_url,
      &assignment.job_id,
      &ConversionError::ComUnavailable("节点队列已满".to_string()),
    )
    .await;
    return Ok(());
  };

  let work_root = std::env::temp_dir().join("alexpdf-worker-pull");
  tokio::fs::create_dir_all(&work_root)
    .await
    .map_err(|e| e.to_string())?;
  let temp_dir = tempfile::tempdir_in(&work_root).map_err(|e| e.to_string())?;

  let ext = std::path::Path::new(&assignment.original_name)
    .extension()
    .and_then(|e| e.to_str())
    .unwrap_or(match assignment.kind {
      crate::wps_com::types::DocumentKind::Word => "docx",
      crate::wps_com::types::DocumentKind::Excel => "xlsx",
    });
  let input_path = temp_dir.path().join(format!("input.{}", ext));
  let output_path = temp_dir.path().join("output.pdf");

  // Keep the lease alive during both file transfers and conversion.
  let cancel_flag = Arc::new(AtomicBool::new(false));
  let (_hb_stop_tx, mut hb_stop_rx) = watch::channel(false);
  let mgr_hb = Arc::clone(manager);
  let gw_hb = gateway_url.to_string();
  let job_id_hb = assignment.job_id.clone();
  let cancel_hb = Arc::clone(&cancel_flag);
  let mut hb_shutdown = worker_shutdown.clone();
  tokio::spawn(async move {
    let mut tick = tokio::time::interval(mgr_hb.liveness_interval().max(Duration::from_millis(25)));
    tick.tick().await;
    loop {
      if *hb_shutdown.borrow() {
        cancel_hb.store(true, Ordering::SeqCst);
        break;
      }
      tokio::select! {
        _ = hb_stop_rx.changed() => break,
        _ = hb_shutdown.changed() => {
          cancel_hb.store(true, Ordering::SeqCst);
          break;
        },
        _ = tick.tick() => {
          let Ok(secret) = mgr_hb.worker_secret() else {
            cancel_hb.store(true, Ordering::SeqCst);
            break;
          };
          let scope = format!("WORKER:POST:/jobs/{}/heartbeat", job_id_hb);
          let ch = Challenge::new(mgr_hb.node_id(), &scope);
          let url = format!("{}/api/gateway/worker/jobs/{}/heartbeat", gw_hb, job_id_hb);
          let req = mgr_hb
            .http_client()
            .post(&url)
            .timeout(mgr_hb.liveness_timeout())
            .json(&WorkerHeartbeatRequest {
              snapshot: mgr_hb.local_telemetry_snapshot(),
            });
          if let Ok(resp) = ch.authorize(req, Some(&secret)).send().await {
            if let Ok(hb) = ch.read_json::<WorkerHeartbeatResponse>(resp, Some(&secret)).await {
              if hb.cancel_requested {
                cancel_hb.store(true, Ordering::SeqCst);
                break;
              }
            }
          }
        }
      }
    }
  });

  if *worker_shutdown.borrow() { return Ok(()); }
  let download = tokio::select! {
    _ = worker_shutdown.changed() => return Ok(()),
    result = download_job_input(manager, gateway_url, &assignment.job_id, assignment.file_size, &input_path) => result,
  };
  if let Err(err) = download {
    report_worker_error(manager, gateway_url, &assignment.job_id, &err).await;
    return Err(err.to_string());
  }

  // 执行本地转换（物理防环类型 PeerDelegatedJob，永不再转发）
  let delegated = PeerDelegatedJob {
    kind: assignment.kind,
    engine: assignment.engine,
    input_path: input_path.clone(),
    output_path: output_path.clone(),
  };
  let result = manager
    .execute_peer_delegated_job_with_cancel(delegated, queue_guard, Some(cancel_flag))
    .await;
  if *worker_shutdown.borrow() { return Ok(()); }
  let _ = tokio::fs::remove_file(&input_path).await;

  // 流式回传转换生成的 PDF 或结构化错误
  match result {
    Ok(conv) => {
      tokio::select! {
        _ = worker_shutdown.changed() => return Ok(()),
        upload = upload_job_pdf(
          manager, gateway_url, &assignment.job_id, &conv.output, conv.file_size, conv.duration_ms,
        ) => upload?,
      }
    }
    Err(err) => {
      report_worker_error(manager, gateway_url, &assignment.job_id, &err).await;
    }
  }

  Ok(())
}

async fn download_job_input(
  manager: &ClusterManager,
  gateway_url: &str,
  job_id: &str,
  expected_size: u64,
  dest: &std::path::Path,
) -> Result<(), ConversionError> {
  let secret = manager.worker_secret().map_err(|msg| ConversionError::ComUnavailable(msg.to_string()))?;
  let scope = format!("WORKER:GET:/jobs/{}/input", job_id);
  let challenge = Challenge::new(manager.node_id(), &scope);
  let url = format!("{}/api/gateway/worker/jobs/{}/input", gateway_url, job_id);

  let req = manager
    .http_client()
    .get(&url)
    .timeout(Duration::from_secs(60));
  let resp = challenge
    .authorize(req, Some(&secret))
    .send()
    .await
    .map_err(|e| ConversionError::ComUnavailable(format!("下载网关源文档失败: {}", e)))?;

  if !resp.status().is_success() {
    return Err(ConversionError::ComUnavailable(format!(
      "网关拒绝下载源文档: HTTP {}",
      resp.status()
    )));
  }

  let mut out = tokio::fs::File::create(dest).await?;
  let mut stream = resp.bytes_stream();
  let mut written = 0u64;
  while let Some(chunk) = stream.next().await {
    let bytes =
      chunk.map_err(|e| ConversionError::ComUnavailable(format!("源文档流中断: {}", e)))?;
    written += bytes.len() as u64;
    if written > MAX_FILE_SIZE as u64 {
      return Err(ConversionError::ComUnavailable("源文档超出大小限制".to_string()));
    }
    out.write_all(&bytes).await?;
  }
  out.flush().await?;
  if expected_size > 0 && written != expected_size {
    return Err(ConversionError::ComUnavailable(format!(
      "源文档下载不完整（预期 {}，实收 {}）",
      expected_size, written
    )));
  }
  Ok(())
}

async fn upload_job_pdf(
  manager: &ClusterManager,
  gateway_url: &str,
  job_id: &str,
  pdf_path: &std::path::Path,
  fallback_size: u64,
  duration_ms: u128,
) -> Result<(), String> {
  let file = tokio::fs::File::open(pdf_path)
    .await
    .map_err(|e| format!("打开输出 PDF 失败: {}", e))?;
  let actual_len = file
    .metadata()
    .await
    .map(|m| m.len())
    .unwrap_or(fallback_size);

  let secret = manager.worker_secret()?;
  let scope = format!("WORKER:POST:/jobs/{}/result", job_id);
  let challenge = Challenge::new(manager.node_id(), &scope);
  let url = format!("{}/api/gateway/worker/jobs/{}/result", gateway_url, job_id);

  let body = Body::wrap_stream(file_stream(file));
  let req = manager
    .http_client()
    .post(&url)
    .timeout(Duration::from_secs(60))
    .header(header::CONTENT_TYPE, "application/pdf")
    .header(header::CONTENT_LENGTH, actual_len.to_string())
    .header(HDR_WORKER_STATUS, "ok")
    .header(HDR_FILE_SIZE, actual_len.to_string())
    .header(HDR_DURATION_MS, duration_ms.to_string())
    .body(body);

  use reqwest::header;
  let resp = challenge
    .authorize(req, Some(&secret))
    .send()
    .await
    .map_err(|e| format!("回传 PDF 至网关失败: {}", e))?;

  if !resp.status().is_success() {
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    return Err(format!("网关拒收 PDF 结果 (HTTP {}): {}", status, text));
  }
  Ok(())
}

async fn report_worker_error(
  manager: &ClusterManager,
  gateway_url: &str,
  job_id: &str,
  err: &ConversionError,
) {
  let Ok(secret) = manager.worker_secret() else { return };
  let scope = format!("WORKER:POST:/jobs/{}/result", job_id);
  let challenge = Challenge::new(manager.node_id(), &scope);
  let url = format!("{}/api/gateway/worker/jobs/{}/result", gateway_url, job_id);

  let req = manager
    .http_client()
    .post(&url)
    .timeout(Duration::from_secs(10))
    .header(HDR_WORKER_STATUS, "error")
    .header(HDR_ERROR_CODE, err.code())
    .body(err.to_string());
  let _ = challenge.authorize(req, Some(&secret)).send().await;
}
