//! 本机控制面的局域网网关管理接口（挂载于 `127.0.0.1:24568/api/gateway/*`）。

use std::sync::Arc;

use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::gateway::GatewayStatusResponse;
use crate::settings;
use crate::state::AppState;

use super::convert::ErrorResponse;

#[derive(Debug, Deserialize, ToSchema)]
pub struct UpdateGatewayConfigRequest {
  pub enabled: Option<bool>,
  pub port: Option<u16>,
  pub spool_ttl_secs: Option<u64>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct GenerateGatewayTokenResponse {
  pub token: String,
  pub gateway: GatewayStatusResponse,
}

#[utoipa::path(
  get,
  path = "/api/gateway/status",
  tag = "gateway",
  responses((status = 200, description = "局域网 API 网关状态", body = GatewayStatusResponse))
)]
pub async fn get_gateway_status(
  State(state): State<Arc<AppState>>,
) -> Json<GatewayStatusResponse> {
  Json(state.gateway.status_response())
}

#[utoipa::path(
  put,
  path = "/api/gateway/config",
  tag = "gateway",
  request_body = UpdateGatewayConfigRequest,
  responses(
    (status = 200, description = "更新后的网关状态", body = GatewayStatusResponse),
    (status = 400, description = "未配置强令牌或端口冲突", body = ErrorResponse),
  )
)]
pub async fn update_gateway_config(
  State(state): State<Arc<AppState>>,
  Json(payload): Json<UpdateGatewayConfigRequest>,
) -> impl IntoResponse {
  match state
    .gateway
    .update_config(
      Arc::clone(&state),
      payload.enabled,
      payload.port,
      payload.spool_ttl_secs,
    )
    .await
  {
    Ok(status) => {
      persist_gateway_settings(&state);
      (StatusCode::OK, Json(status)).into_response()
    }
    Err(message) => {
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
  path = "/api/gateway/token/generate",
  tag = "gateway",
  responses((status = 200, description = "生成 64 位高强度随机 API 令牌并保存", body = GenerateGatewayTokenResponse))
)]
pub async fn generate_gateway_token(
  State(state): State<Arc<AppState>>,
) -> impl IntoResponse {
  let token = settings::generate_api_token();
  if let Err(message) = state.gateway.save_api_token(Some(token.clone())) {
    return (
      StatusCode::BAD_REQUEST,
      Json(ErrorResponse {
        success: false,
        message,
      }),
    )
      .into_response();
  }

  (
    StatusCode::OK,
    Json(GenerateGatewayTokenResponse {
      token,
      gateway: state.gateway.status_response(),
    }),
  )
    .into_response()
}

fn persist_gateway_settings(state: &AppState) {
  if let Err(err) = settings::modify_desktop_settings(|desktop| desktop.gateway = state.gateway.current_config()) {
    tracing::warn!("failed to persist gateway settings: {}", err);
  }
}
