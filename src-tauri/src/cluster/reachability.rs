//! 节点入站网络可达性双向互测与诊断（检测 Windows 防火墙半通拦截假象）。
//!
//! 当某台员工电脑开启了 P2P 广播（出站 UDP 畅通），但本机防火墙拦截了入站 TCP `:24569` 时，
//! 通过请求任一在线直连同伴反向回拨探测本机端口，精准定位入站阻断并推荐切换至零端口「反向连接模式」。

use std::net::SocketAddr;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::auth::Challenge;
use super::worker_hub::PULL_ADDR_PREFIX;
use super::ClusterManager;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum InboundPortTarget {
  PeerService,
  LanGateway,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyInboundRequest {
  pub target_port: u16,
  pub target_kind: InboundPortTarget,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyInboundResponse {
  pub reachable: bool,
  pub tested_address: String,
  pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ReachabilityDiagnosticReport {
  pub peer_sharing_active: bool,
  pub peer_port: u16,
  /// 已启用端口的回拨结果，未验证或未启用时为 null。
  pub peer_inbound_reachable: Option<bool>,
  pub gateway_active: bool,
  pub gateway_port: u16,
  /// 已启用端口的回拨结果，未验证或未启用时为 null。
  pub gateway_inbound_reachable: Option<bool>,
  pub worker_pull_active: bool,
  pub verified_by_peer: Option<String>,
  pub summary: String,
  pub recommendation: String,
}

/// 同伴侧执行回拨探测：仅允许探测当前 TCP 连接的发起方源 IP，杜绝第三方地址探测。
pub async fn execute_callback_probe(
  manager: &ClusterManager,
  caller_remote: SocketAddr,
  req: &VerifyInboundRequest,
) -> VerifyInboundResponse {
  let target_addr = SocketAddr::new(caller_remote.ip(), req.target_port);
  let path = match req.target_kind {
    InboundPortTarget::PeerService => "/peer/v1/ping",
    InboundPortTarget::LanGateway => "/health",
  };
  let url = format!("http://{}{}", target_addr, path);

  let builder = manager
    .http_client()
    .get(&url)
    .timeout(Duration::from_millis(1_500));
  let builder = match req.target_kind {
    InboundPortTarget::PeerService => {
      let ch = Challenge::new(manager.node_id(), "GET:/peer/v1/ping");
      ch.authorize(builder, manager.cluster_secret().as_deref())
    }
    InboundPortTarget::LanGateway => builder,
  };
  let probe = builder.send().await;

  match probe {
    Ok(resp) if resp.status().is_success() => VerifyInboundResponse {
      reachable: true,
      tested_address: target_addr.to_string(),
      error: None,
    },
    Ok(resp) => VerifyInboundResponse {
      reachable: false,
      tested_address: target_addr.to_string(),
      error: Some(format!("HTTP {}", resp.status())),
    },
    Err(err) => VerifyInboundResponse {
      reachable: false,
      tested_address: target_addr.to_string(),
      error: Some(err.to_string()),
    },
  }
}

/// 本机发起入站可达性诊断：选取在线 P2P 同伴协助回拨验证 `:24569` 与 `:24570` 是否被防火墙拦截。
pub async fn diagnose_inbound_reachability(
  manager: &ClusterManager,
  gateway_active: bool,
  gateway_port: u16,
) -> ReachabilityDiagnosticReport {
  let peer_sharing_active = manager.is_sharing_active();
  let peer_port = manager.peer_port();
  let worker_pull_active = manager.is_worker_pull_active();

  // 若当前仅使用免端口反向连接模式，无需任何入站端口放行
  if worker_pull_active && !peer_sharing_active && !gateway_active {
    return ReachabilityDiagnosticReport {
      peer_sharing_active,
      peer_port,
      peer_inbound_reachable: None,
      gateway_active,
      gateway_port,
      gateway_inbound_reachable: None,
      worker_pull_active,
      verified_by_peer: None,
      summary: "当前处于免防火墙反向连接模式（0 入站监听端口），不受本机防火墙影响".to_string(),
      recommendation: "员工电脑推荐保持此模式，无需管理员权限或配置防火墙规则".to_string(),
    };
  }

  if !peer_sharing_active && !gateway_active {
    return ReachabilityDiagnosticReport {
      peer_sharing_active,
      peer_port,
      peer_inbound_reachable: None,
      gateway_active,
      gateway_port,
      gateway_inbound_reachable: None,
      worker_pull_active,
      verified_by_peer: None,
      summary: "尚未开启 P2P 算力服务或 API 网关，无需检测 TCP 入站端口".to_string(),
      recommendation: "若在受防火墙限制的员工电脑上共享算力，建议直接启用下方「免防火墙反向连接网关」模式".to_string(),
    };
  }

  // 查找一台在线的直连 P2P 同伴协助反向回拨探测
  let helper_peer = manager
    .peer_views()
    .into_iter()
    .find(|p| p.online && !p.address.starts_with(PULL_ADDR_PREFIX));

  let Some(helper) = helper_peer else {
    return ReachabilityDiagnosticReport {
      peer_sharing_active,
      peer_port,
      peer_inbound_reachable: None,
      gateway_active,
      gateway_port,
      gateway_inbound_reachable: None,
      worker_pull_active,
      verified_by_peer: None,
      summary: "本机监听已就绪；暂未发现其他直连同伴协助跨机入站回拨互测".to_string(),
      recommendation: "若其他设备无法调用本机，请检查 Windows 防火墙是否同时勾选了「专用网络」与「公用网络」，或改用免端口「反向连接网关」模式".to_string(),
    };
  };

  let peer_inbound_reachable = if peer_sharing_active {
    request_peer_callback(
      manager,
      &helper.address,
      peer_port,
      InboundPortTarget::PeerService,
    )
    .await
  } else {
    None
  };

  let gateway_inbound_reachable = if gateway_active {
    request_peer_callback(
      manager,
      &helper.address,
      gateway_port,
      InboundPortTarget::LanGateway,
    )
    .await
  } else {
    None
  };

  let any_blocked = peer_inbound_reachable == Some(false) || gateway_inbound_reachable == Some(false);
  let (summary, recommendation) = if any_blocked {
    (
      format!(
        "经同伴 {} 实测回拨：本机入站连接被拦截（疑似系统防火墙或安全软件阻断）",
        helper.node_name
      ),
      "员工电脑建议直接切换至「免防火墙反向连接网关」模式（无需放行端口）；若本机需作为网关节点，请在系统防火墙中允许 AlexPDF 通过专用与公用网络。".to_string(),
    )
  } else if (peer_sharing_active && peer_inbound_reachable.is_none())
    || (gateway_active && gateway_inbound_reachable.is_none()) {
    (
      "尚未取得所有已开启端口的回拨结果".to_string(),
      "请确认协助节点在线、支持入站诊断，并使用相同的集群口令后重试。".to_string(),
    )
  } else {
    (
      format!("经同伴 {} 实测回拨：本机入站端口畅通，局域网可正常直连调度", helper.node_name),
      "网络入站状态健康，无需额外调整。".to_string(),
    )
  };

  ReachabilityDiagnosticReport {
    peer_sharing_active,
    peer_port,
    peer_inbound_reachable,
    gateway_active,
    gateway_port,
    gateway_inbound_reachable,
    worker_pull_active,
    verified_by_peer: (peer_inbound_reachable.is_some() || gateway_inbound_reachable.is_some())
      .then(|| format!("{} ({})", helper.node_name, helper.address)),
    summary,
    recommendation,
  }
}

async fn request_peer_callback(
  manager: &ClusterManager,
  helper_addr: &str,
  target_port: u16,
  target_kind: InboundPortTarget,
) -> Option<bool> {
  let secret = manager.cluster_secret();
  let challenge = Challenge::new(manager.node_id(), "POST:/peer/v1/verify-inbound");
  let url = format!("http://{}/peer/v1/verify-inbound", helper_addr);
  let req = manager
    .http_client()
    .post(&url)
    .timeout(Duration::from_millis(2_500))
    .json(&VerifyInboundRequest {
      target_port,
      target_kind,
    });
  let resp = challenge.authorize(req, secret.as_deref()).send().await.ok()?;
  if !resp.status().is_success() {
    return None;
  }
  let parsed = challenge
    .read_json::<VerifyInboundResponse>(resp, secret.as_deref())
    .await
    .ok()?;
  Some(parsed.reachable)
}
