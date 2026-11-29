//! 智能负载均衡与容灾路由器：
//! - 成本评分 `Cost(n)`（综合排队压力、EWMA 耗时、RTT 与本机优先亲和性）
//! - 两阶段原子租约准入（`/peer/v1/admit` -> `/peer/v1/convert`）
//! - 单文件自动溢出与多节点故障转移（严格排除 `Visited` 防死循环 + 文档级错误不盲转）
//! - 多文件批量任务跨节点 `FuturesUnordered` 动态分片并行加速（Scatter-Gather）

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use reqwest::Body;
use tokio::io::AsyncWriteExt;
use tracing::{info, warn};
use uuid::Uuid;

use crate::wps_com::types::{BatchItem, ConversionError, DocumentKind, Engine};

use super::auth::Challenge;
use super::types::{
  is_retriable_on_peer, AdmitRequest, AdmitResponse, LocalIngressJob, NodeTelemetrySnapshot,
  RoutedConversionOutput, HDR_DURATION_MS, HDR_ERROR_CODE, HDR_FILE_SIZE, HDR_HOP_BUDGET,
  HDR_LEASE_ID, HDR_VISITED_NODES,
  MAX_REMOTE_FAILOVER_ATTEMPTS,
};
use super::ClusterManager;

const LOCAL_NET_PENALTY_MS: u64 = 0;
const BASE_REMOTE_NET_PENALTY_MS: u64 = 300;

/// 计算单个节点的预期排队+执行时间成本（毫秒，越低越优）。
pub fn compute_load_cost_ms(
  snapshot: &NodeTelemetrySnapshot,
  rtt_ms: Option<u64>,
  is_local: bool,
) -> u64 {
  let active = snapshot.current_load() as u64;
  let ewma = snapshot.ewma_latency_ms.max(100);
  // 若节点完全空闲，基础执行代价为 0.25 * ewma；每多 1 个排队/在途任务叠加 1 * ewma。
  let queue_cost = (ewma / 4).saturating_add(active.saturating_mul(ewma));
  let net_penalty = if is_local {
    LOCAL_NET_PENALTY_MS
  } else {
    BASE_REMOTE_NET_PENALTY_MS.saturating_add(rtt_ms.unwrap_or(5).saturating_mul(2))
  };
  queue_cost.saturating_add(net_penalty)
}

#[derive(Debug, Clone)]
pub(crate) struct CandidatePeer {
  pub node_id: String,
  pub node_name: String,
  pub address: String,
  pub cost_ms: u64,
}

impl ClusterManager {
  /// 单文件智能调度入口（本机空闲优先 -> 过载自动溢出远端 -> 节点级故障自动跨机转移 -> 本地终极兜底）。
  pub async fn dispatch_single(
    self: &Arc<Self>,
    job: LocalIngressJob,
  ) -> Result<RoutedConversionOutput, ConversionError> {
    if job
      .cancel
      .as_ref()
      .is_some_and(|flag| flag.load(Ordering::SeqCst))
    {
      return Err(ConversionError::Cancelled);
    }

    let auto_route = self.is_auto_route_enabled();
    let local_capable = self.may_support_local_kind(job.kind, job.engine);

    let mut visited: HashSet<String> = HashSet::new();
    visited.insert(self.node_id());

    // 未开启跨机自动路由时直接走本机。
    if !auto_route {
      return self.run_on_local_node(&job).await;
    }

    // 统一动态选路与容灾状态机：
    // 每一轮（含首次选路及远端节点 B 断电/报错后的重路由）都实时重算「A 自身当前成本」与「最佳未访问同伴成本」：
    // 1) 若 A 自身未尝试过且此刻空闲/成本低于最佳远端节点（或已无远端候选） -> 回到 A 自身执行；
    //    若 A 自身报可迁移环境故障，则继续进入下一轮尝试远端同伴 C / D。
    // 2) 若 A 自身正忙且远端同伴更优 -> 委派给最佳远端同伴；若该同伴中途断电，下一轮重新实时比对 A 与剩余同伴。
    // 3) 若所有远端候选均繁忙或挂掉，且 A 自身具备转换能力且未失败过 -> 最终保底回到 A 自身排队执行。
    let mut local_attempted_err: Option<ConversionError> = None;
    let mut last_remote_err: Option<ConversionError> = None;
    let mut failover_failures = 0usize;
    let mut safety_hops = 0usize;

    while safety_hops < 14 {
      if job
        .cancel
        .as_ref()
        .is_some_and(|flag| flag.load(Ordering::SeqCst))
      {
        return Err(ConversionError::Cancelled);
      }

      let next_peer = if self.is_auto_route_enabled() && failover_failures < MAX_REMOTE_FAILOVER_ATTEMPTS {
        self.rank_healthy_peers(job.kind, &visited).into_iter().next()
      } else {
        None
      };

      let can_try_local = local_capable && local_attempted_err.is_none();

      // 若已无可用远端同伴，直接由 A 自身执行（或返回最后错误）并结束循环
      let Some(candidate) = next_peer else {
        if can_try_local {
          return self.run_on_local_node(&job).await;
        }
        return Err(
          last_remote_err
            .or(local_attempted_err)
            .unwrap_or_else(|| {
              ConversionError::ComUnavailable("本机及局域网内均无可用的转换节点".to_string())
            }),
        );
      };

      // 实时重取 A 自身此刻负载（例如 B 断电耗时 3 秒期间，A 原本在跑的任务可能已经完成恢复空闲！）
      if can_try_local {
        let now_local_snap = self.local_telemetry_snapshot();
        let now_local_cost = compute_load_cost_ms(&now_local_snap, Some(0), true);
        if now_local_snap.current_load() == 0 && now_local_cost <= candidate.cost_ms {
          safety_hops += 1;
          match self.run_on_local_node(&job).await {
            Ok(out) => return Ok(out),
            Err(err) if !is_retriable_on_peer(&err) => return Err(err),
            Err(err) => {
              warn!(
                "local conversion failed with retriable error ({}), failing over to LAN peers",
                err
              );
              local_attempted_err = Some(err);
              continue;
            }
          }
        }
      }

      safety_hops += 1;
      // 发往 candidate 的 Visited 头只包含此前已访问过的节点，返回后再将 candidate 并入 visited。
      let attempt_res = self.try_delegate_to_peer(&candidate, &job, &visited).await;
      visited.insert(candidate.node_id.clone());

      match attempt_res {
        Ok(PeerAttemptOutcome::Success(out)) => {
          info!(
            "delegated {} -> {} via peer {}",
            job.original_name,
            out.output_path.display(),
            out.executed_by
          );
          return Ok(out);
        }
        Ok(PeerAttemptOutcome::BusyRejected) => {
          // 对方实时负载已满（429），不消耗容灾配额，进入下一轮重新评估 A 自身与其余同伴。
          continue;
        }
        Err(err) if !is_retriable_on_peer(&err) => {
          return Err(err);
        }
        Err(err) => {
          failover_failures += 1;
          warn!(
            "peer {} failed to convert {} (failover {}/{}): {}",
            candidate.address,
            job.original_name,
            failover_failures,
            MAX_REMOTE_FAILOVER_ATTEMPTS,
            err
          );
          last_remote_err = Some(err);
        }
      }
    }

    if local_capable && local_attempted_err.is_none() {
      return self.run_on_local_node(&job).await;
    }

    Err(
      last_remote_err
        .or(local_attempted_err)
        .unwrap_or_else(|| {
          ConversionError::ComUnavailable("本机及局域网内均无可用的转换节点".to_string())
        }),
    )
  }

  /// 多文件批量转换智能并行调度（Scatter-Gather）：
  /// 有可用同伴时按配置并行或串行派发，每个文件完成时报告进度。
  pub async fn dispatch_batch_parallel<F>(
    self: &Arc<Self>,
    kind: DocumentKind,
    engine: Option<Engine>,
    items: &[BatchItem],
    cancel: Option<Arc<AtomicBool>>,
    mut on_progress: F,
  ) -> Option<Vec<(BatchItem, Result<RoutedConversionOutput, ConversionError>)>>
  where
    F: FnMut(usize, usize, &BatchItem) + Send,
  {
    if items.len() <= 1 || !self.is_auto_route_enabled() {
      return None;
    }

    let mut initial_visited = HashSet::new();
    initial_visited.insert(self.node_id());
    let online_peers = self.rank_healthy_peers(kind, &initial_visited);
    if online_peers.is_empty() {
      // 无可用局域网节点时返回 None，让上层复用单机单次 AppGuard 高速批处理。
      return None;
    }

    let total = items.len();
    let local_worker_count = usize::from(self.may_support_local_kind(kind, engine));
    let worker_concurrency = if self.is_parallel_batch_enabled() {
      (local_worker_count + online_peers.len()).clamp(1, 8).min(total)
    } else {
      1
    };

    let jobs = items.iter().cloned().enumerate().map(|(index, item)| {
      let job = LocalIngressJob {
        kind,
        engine,
        original_name: item.file_name.clone(),
        input_path: item.input.clone(),
        output_path: item.output.clone(),
        cancel: cancel.clone(),
      };
      async move { (index, item, self.dispatch_single(job).await) }
    });
    let mut pending = futures_util::stream::iter(jobs).buffer_unordered(worker_concurrency);
    let mut finished = Vec::with_capacity(total);
    while let Some((index, item, result)) = pending.next().await {
      on_progress(finished.len() + 1, total, &item);
      finished.push((index, item, result));
    }
    finished.sort_unstable_by_key(|(index, _, _)| *index);
    Some(
      finished
        .into_iter()
        .map(|(_, item, result)| (item, result))
        .collect(),
    )
  }

  async fn run_on_local_node(
    self: &Arc<Self>,
    job: &LocalIngressJob,
  ) -> Result<RoutedConversionOutput, ConversionError> {
    let res = self
      .execute_local_conversion(
        job.kind,
        job.engine,
        &job.input_path,
        &job.output_path,
        job.cancel.clone(),
        false,
        self.metrics().enter_queue(),
      )
      .await?;
    Ok(RoutedConversionOutput {
      output_path: res.output,
      file_size: res.file_size,
      duration_ms: res.duration_ms,
      executed_by: "本机".to_string(),
    })
  }

  async fn try_delegate_to_peer(
    self: &Arc<Self>,
    peer: &CandidatePeer,
    job: &LocalIngressJob,
    visited: &HashSet<String>,
  ) -> Result<PeerAttemptOutcome, ConversionError> {
    if peer
      .address
      .starts_with(super::worker_hub::PULL_ADDR_PREFIX)
    {
      return self.worker_hub().dispatch_via_pull(self, peer, job).await;
    }

    let Some(_inflight_guard) = self.enter_peer_client_inflight(&peer.node_id) else {
      return Ok(PeerAttemptOutcome::BusyRejected);
    };
    let file_size = tokio::fs::metadata(&job.input_path)
      .await
      .map(|m| m.len())
      .map_err(|e| ConversionError::FileNotFound(e.to_string()))?;

    let self_id = self.node_id();
    let visited_header = visited.iter().cloned().collect::<Vec<_>>().join(",");
    let secret = self.cluster_secret();

    // 阶段 1：轻量级预检准入请求（毫秒级确认对方真实负载并锁定临时租约）
    let admit_url = format!("http://{}/peer/v1/admit", peer.address);
    let requested_engine = job.engine.unwrap_or_else(|| crate::settings::read_desktop_settings().engine);
    let admission = Challenge::new(self_id.clone(), "POST:/peer/v1/admit");
    let admit_req = self
      .http_client()
      .post(&admit_url)
      .timeout(Duration::from_millis(2500))
      .header(HDR_VISITED_NODES, &visited_header)
      .json(&AdmitRequest {
        engine: Some(requested_engine),
        kind: job.kind.label().to_string(),
        file_size,
      });

    let admit_req = admission.authorize(admit_req, secret.as_deref());

    let admit_start = Instant::now();
    let admit_resp = match admit_req.send().await {
      Ok(r) => r,
      Err(err) => {
        self.mark_peer_unreachable(&peer.node_id);
        return Err(ConversionError::ComUnavailable(format!(
          "连接节点 {} 失败（疑似已关机或断网）: {}",
          peer.address, err
        )));
      }
    };
    let rtt_ms = admit_start.elapsed().as_millis() as u64;
    let status = admit_resp.status();

    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
      if let Ok(body) = admission.read_json::<AdmitResponse>(admit_resp, secret.as_deref()).await {
        if body.snapshot.node_id == peer.node_id {
          self.upsert_peer_snapshot(peer.address.clone(), body.snapshot, Some(rtt_ms), "lan_beacon");
        }
      }
      return Ok(PeerAttemptOutcome::BusyRejected);
    }

    if !status.is_success() {
      self.record_peer_outcome(&peer.node_id, false, Some(rtt_ms));
      return Err(ConversionError::ComUnavailable(format!(
        "节点 {} 拒绝准入: HTTP {}",
        peer.address, status
      )));
    }

    let admit_body = admission.read_json::<AdmitResponse>(admit_resp, secret.as_deref()).await.map_err(|err| {
      self.record_peer_outcome(&peer.node_id, false, Some(rtt_ms));
      ConversionError::Unknown(format!("解析节点准入响应失败: {}", err))
    })?;
    if admit_body.snapshot.node_id != peer.node_id || admit_body.engine != Some(requested_engine)
      || self.cluster_secret() != secret {
      return Err(ConversionError::ComUnavailable("准入响应与节点身份、引擎或当前口令不符".into()));
    }
    self.upsert_peer_snapshot(
      peer.address.clone(),
      admit_body.snapshot,
      Some(rtt_ms),
      "lan_beacon",
    );
    if !admit_body.accepted {
      return Ok(PeerAttemptOutcome::BusyRejected);
    }

    // 阶段 2：流式上传源文件并将返回的 PDF 二进制流写入临时文件后原子重命名至目标路径
    let file = tokio::fs::File::open(&job.input_path).await?;
    let reader_stream = stream_upload_file(file);
    let part = reqwest::multipart::Part::stream_with_length(Body::wrap_stream(reader_stream), file_size)
      .file_name(job.original_name.clone());
    let form = reqwest::multipart::Form::new().part("file", part);

    let convert_url = format!("http://{}/peer/v1/convert", peer.address);
    let transfer = Challenge::new(self_id, "POST:/peer/v1/convert");
    let timeout_secs = crate::settings::read_conversion_timeout_secs().saturating_add(15);
    let conv_req = self
      .http_client()
      .post(&convert_url)
      .timeout(Duration::from_secs(timeout_secs))
      .header(HDR_VISITED_NODES, &visited_header)
      .header(HDR_HOP_BUDGET, "0")
      .multipart(form);

    let lease_id = admit_body.lease_id.as_deref().and_then(|id| Uuid::parse_str(id).ok())
      .ok_or_else(|| ConversionError::ComUnavailable("准入响应缺少有效租约".into()))?;
    if !self.is_auto_route_enabled() || self.cluster_secret() != secret {
      return Ok(PeerAttemptOutcome::BusyRejected);
    }
    let conv_req = transfer.authorize(conv_req.header(HDR_LEASE_ID, lease_id.to_string()), secret.as_deref());

    let total_start = Instant::now();
    // 关键极限防护：若远端机器 B 在转换中途突然断电/硬关机，操作系统不会发回 TCP FIN/RST，
    // 常规 HTTP 请求会陷入半开死连接傻等整个转换超时。这里并行跑在途脉搏守护协程：
    // 一旦连续 2 次轻量级 `/peer/v1/ping` 失联（默认约 3s），立即斩断死连接并重路由至其他健康节点！
    let conv_resp = tokio::select! {
      send_res = conv_req.send() => {
        match send_res {
          Ok(r) => r,
          Err(err) => {
            self.mark_peer_unreachable(&peer.node_id);
            return Err(ConversionError::ComUnavailable(format!(
              "远端节点 {} 在转换期间连接中断: {}",
              peer.address, err
            )));
          }
        }
      }
      dead_msg = self.monitor_peer_liveness(&peer.address) => {
        self.mark_peer_unreachable(&peer.node_id);
        return Err(ConversionError::ComUnavailable(dead_msg));
      }
      _ = wait_for_cancel(job.cancel.clone()) => {
        return Err(ConversionError::Cancelled);
      }
    };

    if conv_resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
      return Ok(PeerAttemptOutcome::BusyRejected);
    }

    if !conv_resp.status().is_success() {
      let code_hdr = conv_resp
        .headers()
        .get(HDR_ERROR_CODE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
      let body_text = conv_resp.text().await.unwrap_or_default();
      let mapped = map_remote_error(&code_hdr, &body_text);
      if is_retriable_on_peer(&mapped) {
        self.record_peer_outcome(&peer.node_id, false, None);
      }
      return Err(mapped);
    }

    let remote_duration_ms = conv_resp
      .headers()
      .get(HDR_DURATION_MS)
      .and_then(|v| v.to_str().ok())
      .and_then(|s| s.parse::<u128>().ok());
    let expected_pdf_size = conv_resp
      .headers()
      .get(HDR_FILE_SIZE)
      .and_then(|v| v.to_str().ok())
      .and_then(|s| s.parse::<u64>().ok())
      .or_else(|| conv_resp.content_length());

    if let Some(parent) = job.output_path.parent() {
      tokio::fs::create_dir_all(parent).await?;
    }
    let parent = job.output_path.parent().ok_or_else(|| std::io::Error::other("输出缺少目录"))?;
    let (file, staging_path) = tempfile::Builder::new().prefix(".alexpdf-part-").suffix(".pdf")
      .tempfile_in(parent)?.into_parts();
    let mut out_file = tokio::fs::File::from_std(file);
    let mut written = 0u64;
    let mut first_five = Vec::with_capacity(5);
    let mut tail_window: VecDeque<u8> = VecDeque::with_capacity(1024);
    let mut byte_stream = conv_resp.bytes_stream();
    let chunk_timeout = self.stream_chunk_timeout();

    loop {
      if job
        .cancel
        .as_ref()
        .is_some_and(|flag| flag.load(Ordering::SeqCst))
      {
        return Err(ConversionError::Cancelled);
      }

      let next_chunk = match tokio::time::timeout(chunk_timeout, byte_stream.next()).await {
        Ok(Some(Ok(chunk))) => chunk,
        Ok(None) => break,
        Ok(Some(Err(err))) => {
          self.mark_peer_unreachable(&peer.node_id);
          return Err(ConversionError::ExportFailed(format!(
            "远端节点 {} 回传 PDF 流中途断开（疑似断电或关机）: {}",
            peer.address, err
          )));
        }
        Err(_) => {
          self.mark_peer_unreachable(&peer.node_id);
          return Err(ConversionError::ExportFailed(format!(
            "远端节点 {} 回传 PDF 数据流超时无响应（疑似断电），已丢弃残片并重路由",
            peer.address
          )));
        }
      };

      if first_five.len() < 5 {
        let need = 5 - first_five.len();
        first_five.extend_from_slice(&next_chunk[..next_chunk.len().min(need)]);
      }
      for &b in &next_chunk {
        if tail_window.len() == 1024 {
          tail_window.pop_front();
        }
        tail_window.push_back(b);
      }
      out_file.write_all(&next_chunk).await?;
      written += next_chunk.len() as u64;
    }
    out_file.flush().await?;
    drop(out_file);

    // 三重完整性校验：1) 精确字节长度吻合  2) `%PDF-` 魔数头  3) 尾部包含 `%%EOF` 结束符
    if let Some(expected) = expected_pdf_size {
      if written != expected {
        self.mark_peer_unreachable(&peer.node_id);
        return Err(ConversionError::ExportFailed(format!(
          "远端节点 {} 返回的 PDF 不完整（期望 {} 字节，实际接收 {} 字节），已清理残片并重路由",
          peer.address, expected, written
        )));
      }
    }

    let tail_bytes: Vec<u8> = tail_window.into_iter().collect();
    let has_eof_marker = tail_bytes.windows(5).any(|w| w == b"%%EOF");
    if first_five.as_slice() != b"%PDF-" || !has_eof_marker {
      self.record_peer_outcome(&peer.node_id, false, None);
      return Err(ConversionError::ExportFailed(
        "远端节点返回的 PDF 缺少有效文件头或 %%EOF 结尾标记，已拒绝落盘".to_string(),
      ));
    }

    staging_path.persist(&job.output_path).map_err(|err| err.error)?;
    let elapsed_ms = remote_duration_ms.unwrap_or_else(|| total_start.elapsed().as_millis());
    self.record_peer_outcome(&peer.node_id, true, Some(rtt_ms));

    Ok(PeerAttemptOutcome::Success(RoutedConversionOutput {
      output_path: job.output_path.clone(),
      file_size: written,
      duration_ms: elapsed_ms,
      executed_by: format!("{} ({})", peer.node_name, peer.address),
    }))
  }
}

pub(crate) enum PeerAttemptOutcome {
  Success(RoutedConversionOutput),
  BusyRejected,
}

async fn wait_for_cancel(cancel: Option<Arc<AtomicBool>>) {
  let Some(flag) = cancel else {
    futures_util::future::pending::<()>().await;
    return;
  };
  let mut tick = tokio::time::interval(Duration::from_millis(200));
  loop {
    tick.tick().await;
    if flag.load(Ordering::SeqCst) {
      return;
    }
  }
}

fn stream_upload_file(
  file: tokio::fs::File,
) -> impl futures_util::Stream<Item = Result<Vec<u8>, std::io::Error>> + Send {
  use tokio::io::AsyncReadExt;

  futures_util::stream::unfold(file, |mut f| async move {
    let mut buf = vec![0u8; 64 * 1024];
    match f.read(&mut buf).await {
      Ok(0) => None,
      Ok(n) => {
        buf.truncate(n);
        Some((Ok(buf), f))
      }
      Err(err) => Some((Err(err), f)),
    }
  })
}

fn map_remote_error(code: &str, body_text: &str) -> ConversionError {
  let msg = serde_json::from_str::<serde_json::Value>(body_text)
    .ok()
    .and_then(|v| v.get("message").and_then(|m| m.as_str()).map(String::from))
    .unwrap_or_else(|| body_text.to_string());

  match code {
    "password_protected" => ConversionError::PasswordProtected(msg),
    "file_corrupted" => ConversionError::FileCorrupted(msg),
    "unsupported_format" => ConversionError::UnsupportedFormat(msg),
    "file_not_found" => ConversionError::FileNotFound(msg),
    "cancelled" => ConversionError::Cancelled,
    "timeout" => ConversionError::Timeout(0),
    "com_unavailable" => ConversionError::ComUnavailable(msg),
    _ => ConversionError::ExportFailed(msg),
  }
}
