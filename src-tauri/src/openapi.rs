//! 由 utoipa 自动生成的 OpenAPI 描述。所有 handler 处的 `#[utoipa::path]` 与
//! 这里 `paths()` 列表汇合，schema 通过 `components(schemas(...))` 注册。

use utoipa::{
  openapi::security::{HttpAuthScheme, HttpBuilder, SecurityScheme},
  Modify, OpenApi,
};

use crate::cluster::reachability::ReachabilityDiagnosticReport;
use crate::cluster::types::{ClusterStatusResponse, NodeTelemetrySnapshot, PeerNodeView};
use crate::gateway::{GatewayConfig, GatewayStatusResponse};
use crate::handlers::{
  cluster, convert, diagnostics, gateway, health, preview, result, settings, status, update,
};
use crate::settings::{CollisionStrategy, WatchFolder};
use crate::state::{FileResult, TaskState, TaskStatusResponse, UpdateProgress, UpdateStatus};
use crate::wps_com::types::{
  CapabilitySelfCheckReport, Engine, EngineProbe, EngineSelfCheckItem,
};

struct SecurityAddon;

impl Modify for SecurityAddon {
  fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
    openapi.info.version = env!("CARGO_PKG_VERSION").to_string();
    let components = openapi.components.get_or_insert_with(Default::default);
    components.add_security_scheme(
      "bearer_auth",
      SecurityScheme::Http(
        HttpBuilder::new()
          .scheme(HttpAuthScheme::Bearer)
          .bearer_format("API Token (>=16 chars for LAN Gateway)")
          .build(),
      ),
    );
  }
}

#[derive(OpenApi)]
#[openapi(
  modifiers(&SecurityAddon),
  info(
    title = "AlexPDF · 本地控制面与局域网 API 网关 HTTP 接口契约",
    description = "AlexPDF 内嵌双平面 HTTP 服务：\n1. **本机控制面** (`127.0.0.1:24568`)：提供完整桌面控制、系统诊断、集群拓扑管理与转换接口；启用 API 令牌后 `/api/*` 需携带 `Authorization: Bearer <token>`。\n2. **局域网 API 网关数据面**（默认 `0.0.0.0:24570`，按需开启）：供任意外部后端服务、业务系统或自动化脚本跨机调用，强制校验 `>=16` 位 `Bearer <token>`，仅暴露 `/health`、`/api/queue`、`/api/convert*`、`/api/status/{task_id}`、`/api/result/{task_id}`、`/api/tasks/{task_id}/report.csv`、`/api/cancel/{task_id}`，并将远程产物隔离在自动过期清理的 `gateway-spool` 目录中。批量转换的 results 按提交顺序返回，含失败与跳过项。网关配置校验或绑定失败时保留当前监听。入站诊断只有收到同伴回拨结果才能判断可达性。"
  ),
  paths(
    health::health_check,
    health::check_wps,
    health::get_engine_version,
    diagnostics::get_diagnostics,
    cluster::get_cluster_status,
    cluster::update_cluster_config,
    cluster::run_cluster_self_check,
    cluster::check_cluster_reachability,
    cluster::probe_cluster_peer,
    gateway::get_gateway_status,
    gateway::update_gateway_config,
    gateway::generate_gateway_token,
    settings::get_settings,
    settings::update_settings,
    convert::convert_single,
    convert::convert_from_url,
    convert::convert_batch,
    convert::convert_batch_from_urls,
    status::get_status,
    status::cancel_task,
    status::list_tasks,
    status::get_queue,
    status::get_task_report_csv,
    preview::preview_pdf,
    result::get_result,
    update::check_update,
    update::install_update,
    update::update_progress,
    update::cancel_update,
    update::launch_update,
    update::pending_install_status,
    update::clear_pending_install,
  ),
  components(schemas(
    CollisionStrategy,
    WatchFolder,
    Engine,
    EngineProbe,
    EngineSelfCheckItem,
    CapabilitySelfCheckReport,
    NodeTelemetrySnapshot,
    PeerNodeView,
    ClusterStatusResponse,
    ReachabilityDiagnosticReport,
    GatewayConfig,
    GatewayStatusResponse,
    gateway::UpdateGatewayConfigRequest,
    gateway::GenerateGatewayTokenResponse,
    cluster::UpdateClusterConfigRequest,
    cluster::ProbePeerRequest,
    cluster::ProbePeerResponse,
    TaskState,
    FileResult,
    TaskStatusResponse,
    UpdateStatus,
    UpdateProgress,
    health::HealthResponse,
    health::CheckWpsResponse,
    health::EngineVersionResponse,
    diagnostics::DiagnosticsResponse,
    diagnostics::EngineSection,
    diagnostics::TasksSection,
    diagnostics::RecentFailure,
    diagnostics::StorageSection,
    diagnostics::SecuritySection,
    settings::SettingsResponse,
    settings::UpdateSettingsRequest,
    settings::UpdateSettingsErrorResponse,
    convert::SingleConvertResponse,
    convert::BatchConvertResponse,
    convert::ConvertFromUrlRequest,
    convert::ConvertBatchFromUrlsRequest,
    convert::ErrorResponse,
    status::CancelTaskResponse,
    status::ListTasksResponse,
    status::QueueCounts,
    status::QueueResponse,
    update::UpdateCheckResponse,
    update::UpdateInstallRequest,
    update::UpdateInstallResponse,
    update::PendingInstall,
    update::PendingInstallResponse,
  )),
  tags(
    (name = "health", description = "健康检查与引擎探测"),
    (name = "cluster", description = "局域网算力共享与智能负载均衡"),
    (name = "gateway", description = "外部服务跨机局域网 API 网关"),
    (name = "settings", description = "服务端设置"),
    (name = "convert", description = "文档转换"),
    (name = "tasks", description = "任务状态/历史/取消"),
    (name = "preview", description = "预览转换产物"),
    (name = "update", description = "桌面应用更新分发"),
  ),
)]
pub struct ApiDoc;

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn openapi_and_embedded_web_docs_cover_gateway_cluster_and_result_endpoints() {
    let spec = ApiDoc::openapi();
    assert_eq!(spec.info.version, env!("CARGO_PKG_VERSION"));
    let json = spec.to_json().expect("valid openapi json");
    for required_path in [
      "/api/convert",
      "/api/result/{task_id}",
      "/api/gateway/status",
      "/api/gateway/config",
      "/api/cluster/status",
      "/api/cluster/reachability",
    ] {
      assert!(
        spec.paths.paths.contains_key(required_path),
        "OpenAPI missing path: {}",
        required_path
      );
    }
    assert!(json.contains("bearer_auth"));

    let web_html = include_str!("web/index.html");
    for documented in [
      "/api/result/:task_id",
      "/api/gateway/status",
      "/api/cluster/status",
      "/api/cluster/reachability",
      "/api/cancel/:task_id",
      "lan-gateway",
    ] {
      assert!(
        web_html.contains(documented),
        "web/index.html missing documentation for {}",
        documented
      );
    }
  }
}
