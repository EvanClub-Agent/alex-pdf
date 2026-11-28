//! 局域网节点发现引擎：UDP 组播/子网广播信标 + 静态种子节点 HTTP Gossip 探活。

use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use tokio::net::UdpSocket;
use tokio::sync::watch;
use tracing::{debug, warn};

use super::auth::{sign_message, verify_signature, Challenge};
use uuid::Uuid;
use super::types::{
  NodeTelemetrySnapshot, BEACON_INTERVAL_SECS, BEACON_MAGIC, DEFAULT_PEER_PORT,
  GOSSIP_INTERVAL_SECS, MULTICAST_ADDR,
  PEER_STALE_AFTER_SECS,
};
use super::ClusterManager;

const BEACON_SCOPE: &str = "UDP:BEACON";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BeaconPacket {
  magic: String,
  timestamp: i64,
  signature: Option<String>,
  nonce: Option<Uuid>,
  #[serde(default)]
  leaving: bool,
  telemetry: NodeTelemetrySnapshot,
}

impl BeaconPacket {
  fn context(&self) -> Option<String> {
    serde_json::to_string(&(self.nonce?, self.leaving, &self.telemetry)).ok()
  }

  fn new(telemetry: NodeTelemetrySnapshot, leaving: bool, secret: Option<&str>) -> Self {
    let mut p = Self {
      magic: BEACON_MAGIC.into(),
      timestamp: Utc::now().timestamp(),
      signature: None,
      nonce: Some(Uuid::new_v4()),
      leaving,
      telemetry,
    };
    if let (Some(key), Some(context)) = (secret, p.context()) {
      p.signature = Some(sign_message(key, p.timestamp, BEACON_SCOPE, &context));
    }
    p
  }
}

/// 通过无流量 UDP 路由探测获取本机首选局域网出站 IPv4 地址。
pub fn detect_primary_lan_ip() -> Option<Ipv4Addr> {
  let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
  socket.connect((MULTICAST_ADDR, DEFAULT_PEER_PORT)).ok()?;
  match socket.local_addr().ok()?.ip() {
    IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_unspecified() => Some(ip),
    _ => None,
  }
}

/// 标准化节点地址（允许用户仅输入 `192.168.1.20`，自动补齐默认端口 `:24569`）。
pub fn normalize_peer_address(raw: &str, default_port: u16) -> Option<String> {
  let trimmed = raw
    .trim()
    .trim_start_matches("http://")
    .trim_start_matches("https://")
    .trim_end_matches('/');
  if trimmed.is_empty() {
    return None;
  }
  if let Ok(sock) = trimmed.parse::<SocketAddr>() {
    return Some(sock.to_string());
  }
  if trimmed.contains(':') {
    return Some(trimmed.to_string());
  }
  Some(format!("{}:{}", trimmed, default_port))
}

/// 后台常驻的 Gossip 与过期节点清理循环（即使未开启本机广播，作为消费端也可探测发现其他设备）。
pub fn spawn_gossip_poller(manager: Arc<ClusterManager>, mut shutdown: watch::Receiver<bool>) {
  tokio::spawn(async move {
    let client = match reqwest::Client::builder()
      .redirect(reqwest::redirect::Policy::none())
      .timeout(Duration::from_millis(1800))
      .build()
    {
      Ok(c) => c,
      Err(_) => return,
    };

    let mut tick = tokio::time::interval(Duration::from_secs(GOSSIP_INTERVAL_SECS));
    loop {
      tokio::select! {
        _ = shutdown.changed() => {
          if *shutdown.borrow() {
            break;
          }
        }
        _ = tick.tick() => {
          manager.prune_stale_peers(Duration::from_secs(PEER_STALE_AFTER_SECS));
          poll_seed_and_known_peers(&manager, &client).await;
        }
      }
    }
  });
}

/// 开启算力共享或局域网发现时启动的 UDP 组播/广播收发循环。
pub async fn run_udp_discovery(
  manager: Arc<ClusterManager>,
  bind_port: u16,
  mut shutdown: watch::Receiver<bool>,
) {
  let bind_addr = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, bind_port);
  let socket = match UdpSocket::bind(bind_addr).await {
    Ok(s) => s,
    Err(err) => {
      warn!("cluster UDP discovery bind 0.0.0.0:{} failed: {}", bind_port, err);
      return;
    }
  };
  let _ = socket.set_broadcast(true);
  if let Ok(mcast) = MULTICAST_ADDR.parse::<Ipv4Addr>() {
    let _ = socket.join_multicast_v4(mcast, Ipv4Addr::UNSPECIFIED);
    let _ = socket.set_multicast_loop_v4(true);
  }

  let socket = Arc::new(socket);
  let recv_socket = Arc::clone(&socket);
  let recv_manager = Arc::clone(&manager);
  let mut recv_shutdown = shutdown.clone();

  let receiver = tokio::spawn(async move {
    let mut buf = [0u8; 8192];
    loop {
      tokio::select! {
        _ = recv_shutdown.changed() => {
          if *recv_shutdown.borrow() {
            break;
          }
        }
        res = recv_socket.recv_from(&mut buf) => {
          let Ok((len, src_addr)) = res else {
            continue;
          };
          handle_incoming_beacon(&recv_manager, &buf[..len], src_addr);
        }
      }
    }
  });

  let mut tick = tokio::time::interval(Duration::from_secs(BEACON_INTERVAL_SECS));
  loop {
    tokio::select! {
      _ = shutdown.changed() => {
        if *shutdown.borrow() {
          break;
        }
      }
      _ = tick.tick() => {
        if manager.is_sharing_active() {
          broadcast_beacon(&manager, &socket, bind_port).await;
        }
      }
    }
  }

  receiver.abort();
}

async fn broadcast_beacon(manager: &ClusterManager, socket: &UdpSocket, port: u16) {
  let telemetry = manager.local_telemetry_snapshot();
  let packet = BeaconPacket::new(telemetry, false, manager.cluster_secret().as_deref());
  let Ok(bytes) = serde_json::to_vec(&packet) else {
    return;
  };

  for target in broadcast_targets(port) {
    if let Err(err) = socket.send_to(&bytes, &target).await {
      debug!("beacon send to {} skipped: {}", target, err);
    }
  }
}

/// 当节点正常退出或主动关闭算力共享时，同步发送一帧告别信标，让局域网同伴在毫秒级摘除本机。
pub fn send_goodbye_beacon_sync(manager: &ClusterManager) {
  let port = manager.peer_port();
  if port == 0 {
    return;
  }
  let Ok(socket) = std::net::UdpSocket::bind("0.0.0.0:0") else {
    return;
  };
  let _ = socket.set_broadcast(true);

  let mut telemetry = manager.local_telemetry_snapshot();
  telemetry.sharing_active = false;
  let packet = BeaconPacket::new(telemetry, true, manager.cluster_secret().as_deref());
  let Ok(bytes) = serde_json::to_vec(&packet) else {
    return;
  };
  for target in broadcast_targets(port) {
    let _ = socket.send_to(&bytes, &target);
  }
}

fn broadcast_targets(port: u16) -> Vec<String> {
  let mut targets = vec![format!("{}:{}", MULTICAST_ADDR, port)];
  if let Some(ip) = detect_primary_lan_ip() {
    let octets = ip.octets();
    targets.push(format!("{}.{}.{}.255:{}", octets[0], octets[1], octets[2], port));
  }
  targets.push(format!("255.255.255.255:{}", port));
  targets
}

fn handle_incoming_beacon(manager: &ClusterManager, data: &[u8], src: SocketAddr) {
  let Ok(packet) = serde_json::from_slice::<BeaconPacket>(data) else {
    return;
  };
  if packet.magic != BEACON_MAGIC {
    return;
  };
  if packet.telemetry.node_id == manager.node_id() {
    return;
  }
  let now = Utc::now().timestamp();
  let secret = manager.cluster_secret();
  if let Some(key) = secret.as_deref() {
    let (Some(nonce), Some(context)) = (packet.nonce, packet.context()) else { return; };
    if !verify_signature(Some(key), now, Some(packet.timestamp), packet.signature.as_deref(), BEACON_SCOPE, &context)
      || !manager.replay_cache.accept(nonce, packet.timestamp, now) {
      return;
    }
  }

  if packet.leaving {
    manager.mark_peer_graceful_leave(&packet.telemetry.node_id);
    return;
  }

  let peer_addr = SocketAddr::new(src.ip(), packet.telemetry.peer_port).to_string();
  manager.upsert_peer_snapshot(peer_addr, packet.telemetry, None, "lan_beacon");
}

pub async fn probe_single_peer(
  manager: &ClusterManager,
  client: &reqwest::Client,
  raw_addr: &str,
  source: &'static str,
) -> anyhow::Result<NodeTelemetrySnapshot> {
  let default_port = manager.peer_port();
  let addr = normalize_peer_address(raw_addr, default_port)
    .ok_or_else(|| anyhow::anyhow!("无效的节点地址"))?;
  let (snapshot, rtt_ms) = fetch_status(manager, client, &addr).await?;

  // 先提取该节点已知的邻居列表做一跳 Gossip 扩散，再写入路由表。
  let extra_neighbors = snapshot.known_peers.clone();
  manager.upsert_peer_snapshot(addr, snapshot.clone(), Some(rtt_ms), source);

  for neighbor in extra_neighbors.into_iter().take(16) {
    if !manager.has_peer_address(&neighbor) {
      let _ = Box::pin(probe_neighbor_once(manager, client, &neighbor)).await;
    }
  }

  Ok(snapshot)
}

async fn probe_neighbor_once(
  manager: &ClusterManager,
  client: &reqwest::Client,
  neighbor_addr: &str,
) -> anyhow::Result<()> {
  let default_port = manager.peer_port();
  let Some(addr) = normalize_peer_address(neighbor_addr, default_port) else {
    return Ok(());
  };
  let (snapshot, rtt_ms) = fetch_status(manager, client, &addr).await?;
  manager.upsert_peer_snapshot(addr, snapshot, Some(rtt_ms), "seed_gossip");
  Ok(())
}

async fn fetch_status(
  manager: &ClusterManager,
  client: &reqwest::Client,
  addr: &str,
) -> anyhow::Result<(NodeTelemetrySnapshot, u64)> {
  let challenge = Challenge::new(manager.node_id(), "GET:/peer/v1/status");
  let secret = manager.cluster_secret();
  let req = client
    .get(format!("http://{}/peer/v1/status", addr))
    .timeout(Duration::from_millis(1800));
  let start = Instant::now();
  let resp = challenge
    .authorize(req, secret.as_deref())
    .send()
    .await?
    .error_for_status()?;
  let snapshot: NodeTelemetrySnapshot = challenge.read_json(resp, secret.as_deref()).await?;
  anyhow::ensure!(
    !snapshot.node_id.is_empty() && snapshot.node_id != challenge.origin,
    "节点身份无效或指向本机"
  );
  anyhow::ensure!(secret == manager.cluster_secret(), "集群口令已变更");
  Ok((snapshot, start.elapsed().as_millis() as u64))
}

async fn poll_seed_and_known_peers(manager: &ClusterManager, client: &reqwest::Client) {
  let mut targets = manager.seed_peers();
  for addr in manager.known_peer_addresses() {
    if !targets.contains(&addr) {
      targets.push(addr);
    }
  }
  for target in targets {
    let _ = probe_single_peer(manager, client, &target, "seed_gossip").await;
  }
}
