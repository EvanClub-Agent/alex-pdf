//! 本机控制面集群管理接口（挂载于 `127.0.0.1:24568/api/cluster/*`）。

use std::sync::Arc;

use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::cluster::reachability::{diagnose_inbound_reachability, ReachabilityDiagnosticReport};
use crate::cluster::types::{ClusterStatusResponse, PeerNodeView};
use crate::settings;
use crate::state::AppState;
use crate::wps_com::types::CapabilitySelfCheckReport;

use super::convert::ErrorResponse;

#[derive(Debug, Deserialize, ToSchema)]
pub struct UpdateClusterConfigRequest {
  pub node_name: Option<String>,
  pub share_compute_enabled: Option<bool>,
  pub auto_route_enabled: Option<bool>,
  pub parallel_batch_enabled: Option<bool>,
  pub max_shared_queue: Option<u32>,
  /// 传空字符串 `""` 表示清空口令（切回开放互通）；省略字段则保持原口令不变。
  pub cluster_secret: Option<String>,
  pub seed_peers: Option<Vec<String>>,
  pub worker_pull_enabled: Option<bool>,
  pub worker_gateway_url: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct ProbePeerRequest {
  pub address: String,
  #[serde(default)]
  pub save_as_seed: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ProbePeerResponse {
  pub success: bool,
  pub peer: PeerNodeView,
}

#[utoipa::path(
  get,
  path = "/api/cluster/status",
  tag = "cluster",
  responses((status = 200, description = "局域网集群状态与同伴设备列表", body = ClusterStatusResponse))
)]
pub async fn get_cluster_status(State(state): State<Arc<AppState>>) -> Json<ClusterStatusResponse> {
  Json(state.cluster.status_response())
}

#[utoipa::path(
  put,
  path = "/api/cluster/config",
  tag = "cluster",
  request_body = UpdateClusterConfigRequest,
  responses(
    (status = 200, description = "更新后的集群状态", body = ClusterStatusResponse),
    (status = 400, description = "自检未通过或配置错误", body = ErrorResponse),
  )
)]
pub async fn update_cluster_config(
  State(state): State<Arc<AppState>>,
  Json(payload): Json<UpdateClusterConfigRequest>,
) -> impl IntoResponse {
  let secret_change = payload.cluster_secret.map(|raw| {
    let trimmed = raw.trim().to_string();
    if trimmed.is_empty() {
      None
    } else {
      Some(trimmed)
    }
  });

  let worker_pull_enabled = payload.worker_pull_enabled;
  let worker_gateway_url = payload.worker_gateway_url;

  match state
    .cluster
    .update_config(
      payload.node_name,
      payload.share_compute_enabled,
      payload.auto_route_enabled,
      payload.parallel_batch_enabled,
      payload.max_shared_queue,
      secret_change,
      payload.seed_peers,
      true,
    )
    .await
  {
    Ok(_) => {
      if worker_pull_enabled.is_some() || worker_gateway_url.is_some() {
        if let Err(message) = state
          .cluster
          .update_worker_pull_config(worker_pull_enabled, worker_gateway_url)
          .await
        {
          persist_cluster_config(&state);
          return (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
              success: false,
              message,
            }),
          )
            .into_response();
        }
      }
      persist_cluster_config(&state);
      (StatusCode::OK, Json(state.cluster.status_response())).into_response()
    }
    Err(message) => {
      persist_cluster_config(&state);
      (
        StatusCode::BAD_REQUEST,
        Json(ErrorResponse {
          success: false,
          message,
        }),
      )
        .into_response()
    }
  }
}

#[utoipa::path(
  post,
  path = "/api/cluster/self-check",
  tag = "cluster",
  responses((status = 200, description = "本机转换引擎真实导出自检报告", body = CapabilitySelfCheckReport))
)]
pub async fn run_cluster_self_check(
  State(state): State<Arc<AppState>>,
) -> Json<CapabilitySelfCheckReport> {
  Json(state.cluster.run_self_check().await)
}

#[utoipa::path(
  get,
  path = "/api/cluster/reachability",
  tag = "cluster",
  responses((status = 200, description = "本机入站网络可达性与防火墙诊断报告", body = ReachabilityDiagnosticReport))
)]
pub async fn check_cluster_reachability(
  State(state): State<Arc<AppState>>,
) -> Json<ReachabilityDiagnosticReport> {
  let report = diagnose_inbound_reachability(
    &state.cluster,
    state.gateway.is_active(),
    state.gateway.port(),
  )
  .await;
  Json(report)
}

#[utoipa::path(
  post,
  path = "/api/cluster/peers/probe",
  tag = "cluster",
  request_body = ProbePeerRequest,
  responses(
    (status = 200, description = "节点探测成功", body = ProbePeerResponse),
    (status = 400, description = "节点不可达或鉴权失败", body = ErrorResponse),
  )
)]
pub async fn probe_cluster_peer(
  State(state): State<Arc<AppState>>,
  Json(payload): Json<ProbePeerRequest>,
) -> impl IntoResponse {
  match state.cluster.probe_peer_manually(&payload.address).await {
    Ok(peer) => {
      if payload.save_as_seed {
        let mut seeds = state.cluster.seed_peers();
        if !seeds.contains(&peer.address) {
          seeds.push(peer.address.clone());
          let _ = state
            .cluster
            .update_config(None, None, None, None, None, None, Some(seeds), true)
            .await;
          persist_cluster_config(&state);
        }
      }
      (
        StatusCode::OK,
        Json(ProbePeerResponse {
          success: true,
          peer,
        }),
      )
        .into_response()
    }
    Err(message) => (
      StatusCode::BAD_REQUEST,
      Json(ErrorResponse {
        success: false,
        message: format!("探测节点失败: {}", message),
      }),
    )
      .into_response(),
  }
}

fn persist_cluster_config(state: &AppState) {
  if let Err(err) = settings::modify_desktop_settings(|desktop| desktop.cluster = state.cluster.current_config()) {
    tracing::warn!("failed to persist cluster settings: {}", err);
  }
}
