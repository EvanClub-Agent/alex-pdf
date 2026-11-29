import { useState } from "react";
import axios from "axios";
import clsx from "clsx";
import {
  Activity,
  ArrowRight,
  CheckCircle2,
  Copy,
  Globe,
  KeyRound,
  Link2,
  Loader2,
  Network,
  Plus,
  RefreshCw,
  Server,
  ShieldAlert,
  ShieldCheck,
  Trash2,
  Wifi,
  XCircle
} from "lucide-react";

import {
  checkClusterReachability,
  generateGatewayToken,
  getGatewayStatus,
  probeClusterPeer,
  runClusterSelfCheck,
  updateClusterConfig,
  updateGatewayConfig
} from "../services/api";
import type {
  CapabilitySelfCheckReport,
  ClusterStatusResponse,
  GatewayStatusResponse,
  PeerNodeView,
  ReachabilityDiagnosticReport
} from "../types";

type ClusterTab = "topology" | "gateway" | "worker";

type ClusterViewProps = {
  cluster: ClusterStatusResponse | null;
  gateway: GatewayStatusResponse | null;
  loading: boolean;
  onRefresh: () => Promise<void>;
  onClusterUpdated: (next: ClusterStatusResponse) => void;
  currentToken: string | null;
  onTokenGenerated: (token: string) => void;
  onGatewayUpdated: (next: GatewayStatusResponse) => void;
};

function extractApiError(err: unknown, fallback: string): string {
  if (axios.isAxiosError(err)) {
    const msg = (err.response?.data as { message?: string } | undefined)?.message;
    if (msg) return msg;
  }
  return err instanceof Error ? err.message : fallback;
}

function peerStateBadge(peer: PeerNodeView): {
  label: string;
  tone: "success" | "processing" | "failed" | "ready";
} {
  if (!peer.online) return { label: "离线", tone: "failed" };
  if (peer.circuit_state === "open") return { label: "熔断冷却", tone: "failed" };
  if (!peer.sharing_active) return { label: "未共享", tone: "ready" };
  const load = peer.in_flight + peer.queued_tasks + peer.reserved_leases;
  if (load >= peer.max_shared_queue) return { label: "满载", tone: "processing" };
  if (load > 0) return { label: `运行 ${load}/${peer.max_shared_queue}`, tone: "processing" };
  return { label: "空闲就绪", tone: "success" };
}

export function ClusterView({
  cluster,
  gateway,
  loading,
  onRefresh,
  onClusterUpdated,
  currentToken,
  onTokenGenerated,
  onGatewayUpdated
}: ClusterViewProps) {
  const [activeTab, setActiveTab] = useState<ClusterTab>("topology");
  const [busyAction, setBusyAction] = useState<string | null>(null);
  const [bannerError, setBannerError] = useState<string | null>(null);
  const [bannerSuccess, setBannerSuccess] = useState<string | null>(null);

  const [showGeneratedToken, setShowGeneratedToken] = useState(false);
  const generatedToken = showGeneratedToken ? currentToken : null;
  const [gatewayPortDraft, setGatewayPortDraft] = useState<string>("");
  const [gatewayTtlDraft, setGatewayTtlDraft] = useState<string>("");

  const [reachability, setReachability] = useState<ReachabilityDiagnosticReport | null>(null);

  const [nameDraft, setNameDraft] = useState<string>("");
  const [queueCapDraft, setQueueCapDraft] = useState<string>("");
  const [secretDraft, setSecretDraft] = useState<string>("");
  const [peerInput, setPeerInput] = useState<string>("");
  const [workerGatewayDraft, setWorkerGatewayDraft] = useState<string>("");

  const effectiveName = nameDraft || cluster?.node_name || "";
  const effectiveQueueCap = queueCapDraft || (cluster ? String(cluster.max_shared_queue) : "2");
  const effectiveWorkerGateway = workerGatewayDraft || cluster?.worker_gateway_url || "";
  const effectiveGatewayPort = gatewayPortDraft || (gateway ? String(gateway.bind_port) : "24570");
  const effectiveGatewayTtl =
    gatewayTtlDraft || (gateway ? String(gateway.spool_ttl_secs) : "7200");

  const copyText = async (text: string, label: string) => {
    try {
      await navigator.clipboard.writeText(text);
      setBannerSuccess(`已复制${label}`);
    } catch {
      setBannerError(`复制${label}失败，请手动复制`);
    }
  };

  const handleToggleGateway = async (enabled: boolean) => {
    setBusyAction("gatewayToggle");
    setBannerError(null);
    setBannerSuccess(null);
    try {
      const next = await updateGatewayConfig({ enabled });
      onGatewayUpdated(next);
      setBannerSuccess(
        enabled
          ? `局域网 API 网关已启动：${next.endpoint_url ?? `0.0.0.0:${next.bind_port}`}`
          : "已关闭局域网 API 网关"
      );
    } catch (err) {
      setBannerError(extractApiError(err, "切换网关状态失败"));
      const latest = await getGatewayStatus().catch(() => null);
      if (latest) onGatewayUpdated(latest);
    } finally {
      setBusyAction(null);
    }
  };

  const handleGenerateGatewayToken = async () => {
    setBusyAction("gatewayToken");
    setBannerError(null);
    setBannerSuccess(null);
    try {
      const res = await generateGatewayToken();
      onTokenGenerated(res.token);
      setShowGeneratedToken(true);
      onGatewayUpdated(res.gateway);
      setBannerSuccess("已生成 64 位 API Bearer 令牌，请复制保存到调用方配置中");
    } catch (err) {
      setBannerError(extractApiError(err, "生成 API 令牌失败"));
    } finally {
      setBusyAction(null);
    }
  };

  const handleSaveGatewayParams = async () => {
    const port = Number.parseInt(effectiveGatewayPort, 10);
    const ttl = Number.parseInt(effectiveGatewayTtl, 10);
    if (!Number.isFinite(port) || port < 1024 || port > 65535 || port === 24568) {
      setBannerError("网关端口需在 1024–65535 之间且不能为 24568");
      return;
    }
    if (!Number.isFinite(ttl) || ttl < 300 || ttl > 86400) {
      setBannerError("暂存清理周期需在 300–86400 秒之间");
      return;
    }
    setBusyAction("gatewayMeta");
    setBannerError(null);
    setBannerSuccess(null);
    try {
      const next = await updateGatewayConfig({ port, spool_ttl_secs: ttl });
      onGatewayUpdated(next);
      setGatewayPortDraft("");
      setGatewayTtlDraft("");
      setBannerSuccess("网关端口与暂存清理周期已更新");
    } catch (err) {
      setBannerError(extractApiError(err, "更新网关参数失败"));
    } finally {
      setBusyAction(null);
    }
  };

  const handleToggleWorkerPull = async (enabled: boolean) => {
    const targetUrl = effectiveWorkerGateway.trim();
    if (enabled && !targetUrl) {
      setBannerError("请先填写网关地址（例如 192.168.1.10:24570）");
      return;
    }
    setBusyAction("workerPull");
    setBannerError(null);
    setBannerSuccess(null);
    try {
      const next = await updateClusterConfig({
        worker_pull_enabled: enabled,
        worker_gateway_url: targetUrl
      });
      onClusterUpdated(next);
      setWorkerGatewayDraft("");
      setBannerSuccess(enabled ? "已通过导出自检并连入网关（零入站端口）" : "已断开反向网关连接");
    } catch (err) {
      setBannerError(extractApiError(err, "切换反向连接失败"));
      await onRefresh();
    } finally {
      setBusyAction(null);
    }
  };

  const handleCheckReachability = async () => {
    setBusyAction("reachability");
    setBannerError(null);
    try {
      const report = await checkClusterReachability();
      setReachability(report);
    } catch (err) {
      setBannerError(extractApiError(err, "执行防火墙入站检测失败"));
    } finally {
      setBusyAction(null);
    }
  };

  const handleToggleShare = async (enabled: boolean) => {
    setBusyAction("share");
    setBannerError(null);
    setBannerSuccess(null);
    try {
      const next = await updateClusterConfig({ share_compute_enabled: enabled });
      onClusterUpdated(next);
      setBannerSuccess(enabled ? "自检通过，已开启同网段 P2P 算力广播" : "已停止 P2P 算力广播");
    } catch (err) {
      setBannerError(extractApiError(err, "切换 P2P 算力共享失败"));
      await onRefresh();
    } finally {
      setBusyAction(null);
    }
  };

  const handleToggleAutoRoute = async (enabled: boolean) => {
    setBusyAction("autoRoute");
    setBannerError(null);
    try {
      const next = await updateClusterConfig({ auto_route_enabled: enabled });
      onClusterUpdated(next);
    } catch (err) {
      setBannerError(extractApiError(err, "更新分流策略失败"));
    } finally {
      setBusyAction(null);
    }
  };

  const handleToggleParallelBatch = async (enabled: boolean) => {
    setBusyAction("parallelBatch");
    setBannerError(null);
    try {
      const next = await updateClusterConfig({ parallel_batch_enabled: enabled });
      onClusterUpdated(next);
    } catch (err) {
      setBannerError(extractApiError(err, "更新并行分片策略失败"));
    } finally {
      setBusyAction(null);
    }
  };

  const handleRunSelfCheck = async () => {
    setBusyAction("selfCheck");
    setBannerError(null);
    setBannerSuccess(null);
    try {
      const report: CapabilitySelfCheckReport = await runClusterSelfCheck();
      await onRefresh();
      if (report.passed) {
        setBannerSuccess("自检通过：本机可正常执行无头 PDF 导出");
      } else {
        setBannerError(
          `自检未通过 — Word: ${report.word.error ?? "不可用"}；Excel: ${
            report.excel.error ?? "不可用"
          }`
        );
      }
    } catch (err) {
      setBannerError(extractApiError(err, "执行导出自检失败"));
    } finally {
      setBusyAction(null);
    }
  };

  const handleSaveNodeMeta = async () => {
    if (!cluster) return;
    const cap = Number.parseInt(effectiveQueueCap, 10);
    if (!Number.isFinite(cap) || cap < 1 || cap > 10) {
      setBannerError("最大并发上限需在 1–10 之间");
      return;
    }
    setBusyAction("meta");
    setBannerError(null);
    setBannerSuccess(null);
    try {
      const next = await updateClusterConfig({
        node_name: effectiveName.trim() || cluster.node_name,
        max_shared_queue: cap
      });
      onClusterUpdated(next);
      setNameDraft("");
      setQueueCapDraft("");
      setBannerSuccess("本机名称与并发上限已保存");
    } catch (err) {
      setBannerError(extractApiError(err, "保存本机配置失败"));
    } finally {
      setBusyAction(null);
    }
  };

  const handleSaveSecret = async (clear = false) => {
    setBusyAction("secret");
    setBannerError(null);
    setBannerSuccess(null);
    try {
      const next = await updateClusterConfig({
        cluster_secret: clear ? "" : secretDraft.trim()
      });
      onClusterUpdated(next);
      setSecretDraft("");
      setBannerSuccess(clear ? "已清除集群口令，反向连接已停用" : "集群共享口令已生效");
    } catch (err) {
      setBannerError(extractApiError(err, "更新集群口令失败"));
    } finally {
      setBusyAction(null);
    }
  };

  const handleProbeAndAddPeer = async () => {
    const target = peerInput.trim();
    if (!target) return;
    setBusyAction("probe");
    setBannerError(null);
    setBannerSuccess(null);
    try {
      const res = await probeClusterPeer(target, true);
      setPeerInput("");
      await onRefresh();
      setBannerSuccess(
        `已接入节点 ${res.peer.node_name} (${res.peer.address}) · ${res.peer.rtt_ms ?? 0} ms`
      );
    } catch (err) {
      setBannerError(extractApiError(err, "探测目标节点失败"));
    } finally {
      setBusyAction(null);
    }
  };

  const handleRemoveSeed = async (addr: string) => {
    if (!cluster) return;
    setBusyAction(`rm-${addr}`);
    setBannerError(null);
    try {
      const nextSeeds = cluster.seed_peers.filter((s) => s !== addr);
      const next = await updateClusterConfig({ seed_peers: nextSeeds });
      onClusterUpdated(next);
    } catch (err) {
      setBannerError(extractApiError(err, "移除静态节点失败"));
    } finally {
      setBusyAction(null);
    }
  };

  const selfCheck = cluster?.self_check;
  const checks = reachability ? [
    ...(reachability.peer_sharing_active ? [reachability.peer_inbound_reachable] : []),
    ...(reachability.gateway_active ? [reachability.gateway_inbound_reachable] : [])
  ] : [];
  const reachabilityTone = checks.includes(false) ? "error" : checks.length && checks.every(v => v === true) ? "ok" : undefined;
  const localSnap = cluster?.local_telemetry;
  const onlinePeers = cluster?.peers.filter((p) => p.online) ?? [];
  const totalPeers = cluster?.peers.length ?? 0;
  const gatewayEndpoint = gateway?.active ? gateway.endpoint_url : null;

  const workerRoleLabel = cluster?.worker_pull_active
    ? cluster.worker_connected
      ? "反向已连网关"
      : "反向重连中"
    : cluster?.sharing_active
      ? "P2P 广播中"
      : "独立节点";

  return (
    <div className="workspace-column wide">
      {/* 顶部标题栏 */}
      <div className="page-header">
        <div>
          <h1 className="page-title">算力集群与网关</h1>
          <p className="page-subtitle">
            监控协同渲染节点、部署跨机 HTTP API 网关，或将空闲电脑零端口接入算力池
          </p>
        </div>
        <button
          type="button"
          className="pill-btn tonal compact"
          onClick={() => void onRefresh()}
          disabled={loading}
        >
          <RefreshCw size={14} className={clsx(loading && "spin")} />
          <span>{loading ? "同步中…" : "刷新状态"}</span>
        </button>
      </div>

      {/* 全局提示条 */}
      {bannerError ? (
        <div className="cluster-alert error" role="alert">
          <ShieldAlert size={16} />
          <span>{bannerError}</span>
        </div>
      ) : null}

      {bannerSuccess ? (
        <div className="cluster-alert success" role="status">
          <CheckCircle2 size={16} />
          <span>{bannerSuccess}</span>
        </div>
      ) : null}

      {/* 顶部 4 栏折叠细线核心指标带 */}
      <section className="cluster-kpi-strip" aria-label="集群运行概览">
        <button
          type="button"
          className={clsx("cluster-kpi-cell", activeTab === "topology" && "active")}
          onClick={() => setActiveTab("topology")}
        >
          <span className="cluster-kpi-eyebrow">NODES · 在线节点</span>
          <div className="cluster-kpi-main">
            <span className="cluster-kpi-value">{onlinePeers.length}</span>
            <span className="cluster-kpi-unit">/ {totalPeers} 台</span>
          </div>
          <span className="cluster-kpi-sub">
            {cluster?.auto_route_enabled ? "智能分流已开启" : "当前仅本机处理"}
          </span>
        </button>

        <button
          type="button"
          className={clsx("cluster-kpi-cell", activeTab === "gateway" && "active")}
          onClick={() => setActiveTab("gateway")}
        >
          <span className="cluster-kpi-eyebrow">GATEWAY · API 网关</span>
          <div className="cluster-kpi-main">
            <span className={clsx("status-dot", gateway?.active ? "ok" : "idle")} />
            <span className="cluster-kpi-state">
              {gateway?.active ? `运行中 :${gateway.bind_port}` : "未开启"}
            </span>
          </div>
          <span className="cluster-kpi-sub">
            {gateway?.token_valid_for_gateway ? "Bearer 令牌已就绪" : "点击配置跨机入口"}
          </span>
        </button>

        <button
          type="button"
          className={clsx("cluster-kpi-cell", activeTab === "worker" && "active")}
          onClick={() => setActiveTab("worker")}
        >
          <span className="cluster-kpi-eyebrow">WORKER · 本机算力贡献</span>
          <div className="cluster-kpi-main">
            <span
              className={clsx(
                "status-dot",
                cluster?.worker_pull_active || cluster?.sharing_active ? "ok" : "idle"
              )}
            />
            <span className="cluster-kpi-state">{workerRoleLabel}</span>
          </div>
          <span className="cluster-kpi-sub">
            本机 {cluster?.node_name ?? "—"} · 队列上限 {cluster?.max_shared_queue ?? 2}
          </span>
        </button>

        <div className="cluster-kpi-cell static">
          <span className="cluster-kpi-eyebrow">TELEMETRY · 本机吞吐</span>
          <div className="cluster-kpi-main">
            <span className="cluster-kpi-value">
              {(localSnap?.total_handled_local ?? 0) + (localSnap?.total_handled_peer ?? 0)}
            </span>
            <span className="cluster-kpi-unit">份已导出</span>
          </div>
          <span className="cluster-kpi-sub">
            均值 {localSnap ? `${localSnap.ewma_latency_ms} ms` : "—"} · 代转{" "}
            {localSnap?.total_handled_peer ?? 0} 份
          </span>
        </div>
      </section>

      {/* 三角色清晰分栏导航 */}
      <div className="cluster-subnav-bar">
        <div className="mode-tabs" role="tablist" aria-label="集群与网关功能分区">
          <button
            type="button"
            role="tab"
            aria-selected={activeTab === "topology"}
            className={clsx("mode-tab", activeTab === "topology" && "active")}
            onClick={() => setActiveTab("topology")}
          >
            <Network size={14} />
            <span>协同节点与调度</span>
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={activeTab === "gateway"}
            className={clsx("mode-tab", activeTab === "gateway" && "active")}
            onClick={() => setActiveTab("gateway")}
          >
            <Globe size={14} />
            <span>API 网关服务</span>
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={activeTab === "worker"}
            className={clsx("mode-tab", activeTab === "worker" && "active")}
            onClick={() => setActiveTab("worker")}
          >
            <Server size={14} />
            <span>贡献本机算力</span>
          </button>
        </div>

        <span className="cluster-secret-indicator">
          <KeyRound size={13} />
          <span>
            集群口令：{cluster?.cluster_secret_configured ? "已配置 (HMAC)" : "未设置"}
          </span>
        </span>
      </div>

      {/* ==================== TAB 1: 协同节点与调度 ==================== */}
      {activeTab === "topology" ? (
        <>
          <section className="cluster-split-grid" aria-label="任务分发策略">
            <label className="cluster-split-cell row">
              <div>
                <div className="setting-label">过载溢出与自动故障转移</div>
                <div className="setting-desc">
                  本机队列繁忙或未安装 Office/WPS 时，自动调度至空闲节点执行
                </div>
              </div>
              <span className="switch">
                <input
                  type="checkbox"
                  checked={cluster?.auto_route_enabled ?? false}
                  onChange={(e) => void handleToggleAutoRoute(e.target.checked)}
                  disabled={!cluster || busyAction === "autoRoute"}
                />
                <span className="switch-track" />
              </span>
            </label>

            <label className="cluster-split-cell row">
              <div>
                <div className="setting-label">批量任务跨节点并行分片</div>
                <div className="setting-desc">
                  开启自动分流后，将多文件批次拆分至多台在线电脑并发导出
                </div>
              </div>
              <span className="switch">
                <input
                  type="checkbox"
                  checked={cluster?.parallel_batch_enabled ?? false}
                  onChange={(e) => void handleToggleParallelBatch(e.target.checked)}
                  disabled={!cluster?.auto_route_enabled || busyAction === "parallelBatch"}
                />
                <span className="switch-track" />
              </span>
            </label>
          </section>

          <section className="surface-card" aria-label="在线节点矩阵">
            <div className="surface-card-header">
              <div>
                <h2 className="surface-card-title">
                  协同设备矩阵（在线 {onlinePeers.length} / 共 {totalPeers} 台）
                </h2>
                <p className="surface-card-desc">
                  自动汇总反向连入的员工节点与同子网广播节点，也可手动输入 P2P 节点 IP
                </p>
              </div>
              <div className="row-inline">
                <input
                  type="text"
                  className="field-input"
                  placeholder="节点 IP，如 192.168.1.20"
                  value={peerInput}
                  onChange={(e) => setPeerInput(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === "Enter") void handleProbeAndAddPeer();
                  }}
                />
                <button
                  type="button"
                  className="pill-btn tonal compact"
                  onClick={() => void handleProbeAndAddPeer()}
                  disabled={!peerInput.trim() || busyAction === "probe"}
                >
                  {busyAction === "probe" ? (
                    <Loader2 size={14} className="spin" />
                  ) : (
                    <Plus size={14} />
                  )}
                  <span>添加节点</span>
                </button>
              </div>
            </div>

            {cluster && cluster.seed_peers.length > 0 ? (
              <div className="seed-chips-bar">
                <span className="seed-chips-label">静态种子：</span>
                {cluster.seed_peers.map((addr) => (
                  <span key={addr} className="seed-chip">
                    <span>{addr}</span>
                    <button
                      type="button"
                      className="seed-chip-remove"
                      onClick={() => void handleRemoveSeed(addr)}
                      title={`移除静态节点 ${addr}`}
                      aria-label={`移除静态节点 ${addr}`}
                    >
                      <Trash2 size={12} />
                    </button>
                  </span>
                ))}
              </div>
            ) : null}

            {!cluster || cluster.peers.length === 0 ? (
              <div className="cluster-empty-state">
                <div className="cluster-empty-title">当前暂无已接入的协同算力节点</div>
                <div className="cluster-empty-desc">
                  若本机作为中心入口，请先开启「API 网关服务」并设置集群口令；若作为算力节点，请前往「贡献本机算力」连接网关。
                </div>
                <div className="cluster-empty-actions">
                  <button
                    type="button"
                    className="pill-btn tonal compact"
                    onClick={() => setActiveTab("gateway")}
                  >
                    <span>配置 API 网关服务</span>
                    <ArrowRight size={13} />
                  </button>
                  <button
                    type="button"
                    className="pill-btn tonal compact"
                    onClick={() => setActiveTab("worker")}
                  >
                    <span>将本机接入算力池</span>
                    <ArrowRight size={13} />
                  </button>
                </div>
              </div>
            ) : (
              <div className="peer-matrix-grid">
                {cluster.peers.map((peer) => {
                  const badge = peerStateBadge(peer);
                  const totalLoad = peer.in_flight + peer.queued_tasks + peer.reserved_leases;
                  const ratio = Math.min(
                    100,
                    Math.round((totalLoad / Math.max(1, peer.max_shared_queue)) * 100)
                  );
                  const isOutboundPull = peer.discovery_source === "outbound_worker";
                  return (
                    <div
                      key={peer.node_id}
                      className={clsx("peer-node-card", !peer.online && "offline")}
                    >
                      <div className="peer-node-top">
                        <div className="peer-node-title-wrap">
                          <Wifi
                            size={14}
                            className={peer.online ? "peer-wifi-ok" : "peer-wifi-off"}
                          />
                          <span className="peer-node-name">{peer.node_name}</span>
                        </div>
                        <span className={`status-pill ${badge.tone}`}>
                          <span>{badge.label}</span>
                        </span>
                      </div>

                      <div className="peer-node-addr">
                        <span>{isOutboundPull ? "反向连接 · 免端口" : peer.address}</span>
                        <span>
                          {isOutboundPull
                            ? `评分 ${peer.load_score_ms}`
                            : peer.rtt_ms !== null
                              ? `${peer.rtt_ms} ms`
                              : "P2P"}
                        </span>
                      </div>

                      <div className="peer-engine-tags">
                        <span className={clsx("peer-cap-tag", peer.word_available ? "ok" : "off")}>
                          {peer.word_available ? <CheckCircle2 size={11} /> : <XCircle size={11} />}
                          <span>Word</span>
                        </span>
                        <span className={clsx("peer-cap-tag", peer.excel_available ? "ok" : "off")}>
                          {peer.excel_available ? (
                            <CheckCircle2 size={11} />
                          ) : (
                            <XCircle size={11} />
                          )}
                          <span>Excel</span>
                        </span>
                        <span className="peer-cap-tag neutral">EWMA {peer.ewma_latency_ms}ms</span>
                      </div>

                      <div className="peer-load-bar-wrap">
                        <div className="peer-load-bar-track">
                          <div className="peer-load-bar-fill" style={{ width: `${ratio}%` }} />
                        </div>
                        <div className="peer-load-meta">
                          <span>
                            负载 {totalLoad}/{peer.max_shared_queue}
                          </span>
                          <span>
                            成功 {peer.delegated_succeeded} · 失败 {peer.delegated_failed}
                          </span>
                        </div>
                      </div>
                    </div>
                  );
                })}
              </div>
            )}
          </section>
        </>
      ) : null}

      {/* ==================== TAB 2: API 网关服务 ==================== */}
      {activeTab === "gateway" ? (
        <>
          <section className="surface-card flush" aria-label="局域网 API 网关主控">
            <div className="settings-rows">
              <label className="setting-row">
                <div>
                  <div className="row-inline">
                    <span className="setting-label">启用局域网 API 网关服务</span>
                    <span className={`status-pill ${gateway?.active ? "success" : "ready"}`}>
                      <span>{gateway?.active ? `运行中 :${gateway.bind_port}` : "已关闭"}</span>
                    </span>
                  </div>
                  <div className="setting-desc">
                    供任意外部后端服务、应用或脚本跨机调用转换与下载接口，物理隔离本机管理路由，同时作为协同节点汇聚中心
                  </div>
                </div>
                <span className="switch">
                  <input
                    type="checkbox"
                    checked={gateway?.enabled ?? false}
                    onChange={(e) => void handleToggleGateway(e.target.checked)}
                    disabled={!gateway || busyAction === "gatewayToggle"}
                  />
                  <span className="switch-track" />
                </span>
              </label>

              <div className="setting-row stacked">
                <div className="cluster-endpoint-header">
                  <div>
                    <div className="setting-label">网关接入地址与 API Bearer 令牌</div>
                    <div className="setting-desc">
                      开启网关前需先生成不少于 16 位的访问令牌，外部请求携带{" "}
                      <code>Authorization: Bearer &lt;token&gt;</code>
                    </div>
                  </div>
                  <span
                    className={`status-pill ${
                      gateway?.token_valid_for_gateway ? "success" : "failed"
                    }`}
                  >
                    <span>
                      {gateway?.token_valid_for_gateway ? "令牌已就绪" : "需先生成令牌"}
                    </span>
                  </span>
                </div>

                <div className="cluster-endpoint-bar">
                  <code className="cluster-endpoint-code">{gatewayEndpoint ?? (gateway?.active ? "未获取到局域网地址" : "网关未启动")}</code>
                  <div className="row-inline">
                    <button
                      type="button"
                      className="pill-btn ghost compact"
                      disabled={!gatewayEndpoint}
                      onClick={() => gatewayEndpoint && void copyText(gatewayEndpoint, "网关地址")}
                    >
                      <Copy size={13} />
                      <span>复制地址</span>
                    </button>
                    <button
                      type="button"
                      className="pill-btn ghost compact"
                      disabled={!gatewayEndpoint}
                      onClick={() =>
                        void copyText(
                          `curl -X POST "${gatewayEndpoint}/api/convert?response=file" -H "Authorization: Bearer ${
                            generatedToken ?? "<YOUR_API_TOKEN>"
                          }" -F "file=@report.docx" -o report.pdf`,
                          " cURL 示例"
                        )
                      }
                    >
                      <Copy size={13} />
                      <span>复制 cURL</span>
                    </button>
                    <button
                      type="button"
                      className="pill-btn tonal compact"
                      onClick={() => void handleGenerateGatewayToken()}
                      disabled={busyAction === "gatewayToken"}
                    >
                      <KeyRound size={13} />
                      <span>
                        {gateway?.token_configured ? "重置令牌" : "生成强令牌"}
                      </span>
                    </button>
                  </div>
                </div>

                {generatedToken ? (
                  <div className="cluster-endpoint-bar highlight">
                    <code className="cluster-endpoint-code">{generatedToken}</code>
                    <button
                      type="button"
                      className="pill-btn compact"
                      onClick={() => void copyText(generatedToken, " API 令牌")}
                    >
                      <Copy size={13} />
                      <span>复制新令牌</span>
                    </button>
                  </div>
                ) : null}
              </div>
            </div>
          </section>

          <section className="cluster-split-grid" aria-label="网关参数与员工准入口令">
            <div className="cluster-split-cell">
              <div className="cluster-cell-eyebrow">PORT &amp; SPOOL · 端口与缓存清理</div>
              <div className="setting-label">监听端口与暂存保留时长</div>
              <div className="setting-desc">
                网关转换产物沙箱暂存，支持 <code>?cleanup=true</code> 阅后即焚或超时自动清理
              </div>
              <div className="cluster-inline-controls">
                <label className="cluster-mini-field">
                  <span>端口</span>
                  <input
                    type="number"
                    className="field-input narrow"
                    min={1024}
                    max={65535}
                    value={effectiveGatewayPort}
                    onChange={(e) => setGatewayPortDraft(e.target.value)}
                    disabled={!gateway || busyAction === "gatewayMeta"}
                  />
                </label>
                <label className="cluster-mini-field">
                  <span>保留(秒)</span>
                  <input
                    type="number"
                    className="field-input narrow"
                    min={300}
                    max={86400}
                    value={effectiveGatewayTtl}
                    onChange={(e) => setGatewayTtlDraft(e.target.value)}
                    disabled={!gateway || busyAction === "gatewayMeta"}
                  />
                </label>
                <button
                  type="button"
                  className="pill-btn tonal compact"
                  onClick={() => void handleSaveGatewayParams()}
                  disabled={!gateway || busyAction === "gatewayMeta"}
                >
                  {busyAction === "gatewayMeta" ? "保存中…" : "保存"}
                </button>
              </div>
            </div>

            <div className="cluster-split-cell">
              <div className="cluster-cell-eyebrow">CLUSTER SECRET · 员工节点准入口令</div>
              <div className="row-inline">
                <span className="setting-label">双向 HMAC 集群口令</span>
                <span
                  className={`status-pill ${
                    cluster?.cluster_secret_configured ? "success" : "ready"
                  }`}
                >
                  <span>{cluster?.cluster_secret_configured ? "已启用" : "未设置"}</span>
                </span>
              </div>
              <div className="setting-desc">
                接收员工电脑免防火墙反向连接时必填，网关与员工端须保持一致
              </div>
              <div className="cluster-inline-controls">
                <input
                  type="password"
                  className="field-input"
                  style={{ flex: 1, minWidth: 140 }}
                  placeholder={
                    cluster?.cluster_secret_configured ? "输入新口令覆盖…" : "设置集群共享口令"
                  }
                  value={secretDraft}
                  onChange={(e) => setSecretDraft(e.target.value)}
                  disabled={!cluster || busyAction === "secret"}
                />
                <button
                  type="button"
                  className="pill-btn tonal compact"
                  onClick={() => void handleSaveSecret(false)}
                  disabled={!cluster || busyAction === "secret" || !secretDraft.trim()}
                >
                  保存口令
                </button>
                {cluster?.cluster_secret_configured ? (
                  <button
                    type="button"
                    className="pill-btn ghost compact"
                    onClick={() => void handleSaveSecret(true)}
                    disabled={busyAction === "secret"}
                  >
                    清除
                  </button>
                ) : null}
              </div>
            </div>
          </section>
        </>
      ) : null}

      {/* ==================== TAB 3: 贡献本机算力 ==================== */}
      {activeTab === "worker" ? (
        <>
          <section className="cluster-split-grid" aria-label="本机算力接入方式">
            {/* 推荐方式：免防火墙反向连接 */}
            <div className="cluster-split-cell featured">
              <div className="cluster-cell-top">
                <div>
                  <div className="cluster-cell-eyebrow accent">
                    RECOMMENDED · 0 入站端口 · 免改防火墙
                  </div>
                  <div className="setting-label">反向长连接至网关节点</div>
                </div>
                <label className="switch">
                  <input
                    type="checkbox"
                    aria-label="开启反向连接网关模式"
                    checked={cluster?.worker_pull_enabled ?? false}
                    onChange={(e) => void handleToggleWorkerPull(e.target.checked)}
                    disabled={!cluster || busyAction === "workerPull"}
                  />
                  <span className="switch-track" />
                </label>
              </div>

              <div className="setting-desc">
                员工电脑主动连接中心网关领取任务，支持跨 VLAN 子网，无需开放本地防火墙端口。
              </div>

              <div className="cluster-form-stack">
                <div className="cluster-form-row">
                  <span className="cluster-form-label">目标网关</span>
                  <input
                    type="text"
                    className="field-input"
                    placeholder="如 192.168.1.10:24570"
                    value={effectiveWorkerGateway}
                    onChange={(e) => setWorkerGatewayDraft(e.target.value)}
                    disabled={!cluster || busyAction === "workerPull"}
                  />
                </div>

                <div className="cluster-form-row">
                  <span className="cluster-form-label">集群口令</span>
                  <input
                    type="password"
                    className="field-input"
                    placeholder={
                      cluster?.cluster_secret_configured
                        ? "已配置（输入可更新）"
                        : "必填：与网关一致的口令"
                    }
                    value={secretDraft}
                    onChange={(e) => setSecretDraft(e.target.value)}
                    disabled={!cluster || busyAction === "secret"}
                  />
                  <button
                    type="button"
                    className="pill-btn tonal compact"
                    onClick={() => void handleSaveSecret(false)}
                    disabled={!cluster || busyAction === "secret" || !secretDraft.trim()}
                  >
                    保存
                  </button>
                </div>
              </div>
            </div>

            {/* 备选方式：同网段 P2P 广播 */}
            <div className="cluster-split-cell">
              <div className="cluster-cell-top">
                <div>
                  <div className="cluster-cell-eyebrow">LAN P2P · 同子网直连 (:24569)</div>
                  <div className="setting-label">同网段 UDP 广播共享</div>
                </div>
                <label className="switch">
                  <input
                    type="checkbox"
                    aria-label="开启同网段 P2P 算力共享"
                    checked={cluster?.share_compute_enabled ?? false}
                    onChange={(e) => void handleToggleShare(e.target.checked)}
                    disabled={!cluster || busyAction === "share"}
                  />
                  <span className="switch-track" />
                </label>
              </div>

              <div className="setting-desc">
                适用于无中心网关的小型同子网环境，需系统防火墙放行本机 <code>24569</code> 入站端口。
              </div>

              <div className="cluster-inline-controls" style={{ marginTop: "auto" }}>
                <span className="mono-id">
                  监听：{cluster?.local_ip ? `${cluster.local_ip}:${cluster.peer_port}` : "0.0.0.0:24569"}
                </span>
                <button
                  type="button"
                  className="pill-btn tonal compact"
                  onClick={() => void handleCheckReachability()}
                  disabled={busyAction !== null}
                >
                  {busyAction === "reachability" ? (
                    <Loader2 size={13} className="spin" />
                  ) : (
                    <ShieldCheck size={13} />
                  )}
                  <span>{busyAction === "reachability" ? "检测中…" : "防火墙入站诊断"}</span>
                </button>
              </div>

              {reachability ? (
                <div
                  className={clsx(
                    "cluster-mini-notice",
                    reachabilityTone
                  )}
                >
                  <strong>{reachability.summary}</strong> · {reachability.recommendation}
                </div>
              ) : null}
            </div>
          </section>

          <section className="cluster-split-grid" aria-label="节点参数与引擎自检">
            <div className="cluster-split-cell">
              <div className="cluster-cell-eyebrow">NODE IDENTITY · 节点名称与并发容量</div>
              <div className="setting-label">本机显示名称与接单上限</div>
              <div className="setting-desc">
                设置在集群矩阵中展示的名称，以及允许同时处理的远程文档上限（1–10）
              </div>
              <div className="cluster-inline-controls">
                <input
                  type="text"
                  className="field-input"
                  style={{ flex: 1, minWidth: 130 }}
                  placeholder="节点名称"
                  value={effectiveName}
                  onChange={(e) => setNameDraft(e.target.value)}
                  disabled={!cluster || busyAction === "meta"}
                />
                <input
                  type="number"
                  className="field-input narrow"
                  min={1}
                  max={10}
                  title="最大并发队列"
                  value={effectiveQueueCap}
                  onChange={(e) => setQueueCapDraft(e.target.value)}
                  disabled={!cluster || busyAction === "meta"}
                />
                <button
                  type="button"
                  className="pill-btn tonal compact"
                  onClick={() => void handleSaveNodeMeta()}
                  disabled={!cluster || busyAction === "meta"}
                >
                  {busyAction === "meta" ? "保存中…" : "保存"}
                </button>
              </div>
            </div>

            <div className="cluster-split-cell">
              <div className="cluster-cell-eyebrow">ENGINE GATE · 真实导出自检门禁</div>
              <div className="row-inline" style={{ justifyContent: "space-between" }}>
                <span className="setting-label">本机 Office / WPS 导出能力</span>
                <button
                  type="button"
                  className="pill-btn tonal compact"
                  onClick={() => void handleRunSelfCheck()}
                  disabled={busyAction !== null}
                >
                  {busyAction === "selfCheck" ? (
                    <Loader2 size={13} className="spin" />
                  ) : (
                    <Activity size={13} />
                  )}
                  <span>{busyAction === "selfCheck" ? "自检中…" : "执行自检"}</span>
                </button>
              </div>
              <div className="setting-desc">
                开启反向连接或广播前会自动校验真实 <code>%PDF-</code> 导出，未通过项不会接单
              </div>
              <div className="peer-engine-tags" style={{ marginTop: 4 }}>
                <span
                  className={clsx(
                    "peer-cap-tag",
                    !selfCheck ? "neutral" : selfCheck.word.available ? "ok" : "off"
                  )}
                >
                  <Link2 size={11} />
                  <span>
                    Word:{" "}
                    {!selfCheck
                      ? "待自检"
                      : selfCheck.word.available
                        ? `通过 (${selfCheck.word.latency_ms ?? 0}ms)`
                        : "不可用"}
                  </span>
                </span>
                <span
                  className={clsx(
                    "peer-cap-tag",
                    !selfCheck ? "neutral" : selfCheck.excel.available ? "ok" : "off"
                  )}
                >
                  <Link2 size={11} />
                  <span>
                    Excel:{" "}
                    {!selfCheck
                      ? "待自检"
                      : selfCheck.excel.available
                        ? `通过 (${selfCheck.excel.latency_ms ?? 0}ms)`
                        : "不可用"}
                  </span>
                </span>
              </div>
            </div>
          </section>
        </>
      ) : null}
    </div>
  );
}
