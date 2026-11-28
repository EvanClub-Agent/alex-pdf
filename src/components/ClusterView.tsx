import { useState } from "react";
import axios from "axios";
import clsx from "clsx";
import {
  Activity,
  CheckCircle2,
  Cpu,
  KeyRound,
  Loader2,
  Network,
  Plus,
  RefreshCw,
  Server,
  ShieldAlert,
  Trash2,
  Wifi,
  XCircle
} from "lucide-react";

import {
  probeClusterPeer,
  runClusterSelfCheck,
  updateClusterConfig
} from "../services/api";
import type {
  CapabilitySelfCheckReport,
  ClusterStatusResponse,
  PeerNodeView
} from "../types";

type ClusterViewProps = {
  cluster: ClusterStatusResponse | null;
  loading: boolean;
  onRefresh: () => Promise<void>;
  onClusterUpdated: (next: ClusterStatusResponse) => void;
};

function extractApiError(err: unknown, fallback: string): string {
  if (axios.isAxiosError(err)) {
    const msg = (err.response?.data as { message?: string } | undefined)?.message;
    if (msg) return msg;
  }
  return err instanceof Error ? err.message : fallback;
}

function peerStateBadge(peer: PeerNodeView): { label: string; tone: "success" | "processing" | "failed" | "ready" } {
  if (!peer.online) return { label: "离线", tone: "failed" };
  if (peer.circuit_state === "open") return { label: "熔断冷却中", tone: "failed" };
  if (!peer.sharing_active) return { label: "未开启共享", tone: "ready" };
  const load = peer.in_flight + peer.queued_tasks + peer.reserved_leases;
  if (load >= peer.max_shared_queue) return { label: "队列已满", tone: "processing" };
  if (load > 0) return { label: `转换中 (${load}/${peer.max_shared_queue})`, tone: "processing" };
  return { label: "空闲可用", tone: "success" };
}

export function ClusterView({
  cluster,
  loading,
  onRefresh,
  onClusterUpdated
}: ClusterViewProps) {
  const [busyAction, setBusyAction] = useState<string | null>(null);
  const [bannerError, setBannerError] = useState<string | null>(null);
  const [bannerSuccess, setBannerSuccess] = useState<string | null>(null);

  const [nameDraft, setNameDraft] = useState<string>("");
  const [queueCapDraft, setQueueCapDraft] = useState<string>("");
  const [secretDraft, setSecretDraft] = useState<string>("");
  const [peerInput, setPeerInput] = useState<string>("");

  const effectiveName = nameDraft || cluster?.node_name || "";
  const effectiveQueueCap =
    queueCapDraft || (cluster ? String(cluster.max_shared_queue) : "2");

  const handleToggleShare = async (enabled: boolean) => {
    setBusyAction("share");
    setBannerError(null);
    setBannerSuccess(null);
    try {
      const next = await updateClusterConfig({ share_compute_enabled: enabled });
      onClusterUpdated(next);
      setBannerSuccess(
        enabled
          ? "本机转换能力自检通过，已开启局域网算力共享与广播"
          : "已停止共享本机算力"
      );
    } catch (err) {
      setBannerError(extractApiError(err, "切换算力共享失败"));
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
      setBannerError(extractApiError(err, "更新自动路由策略失败"));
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
      setBannerError(extractApiError(err, "更新批量并行策略失败"));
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
      setBannerError(extractApiError(err, "执行本机转换自检失败"));
    } finally {
      setBusyAction(null);
    }
  };

  const handleSaveNodeMeta = async () => {
    if (!cluster) return;
    const cap = Number.parseInt(effectiveQueueCap, 10);
    if (!Number.isFinite(cap) || cap < 1 || cap > 10) {
      setBannerError("共享并发队列上限需在 1 - 10 之间");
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
      setBannerSuccess("节点名称与队列容量已保存");
    } catch (err) {
      setBannerError(extractApiError(err, "保存节点配置失败"));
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
      setBannerSuccess(clear ? "已清除集群口令（切回同网段免密互通）" : "集群 HMAC 共享口令已生效");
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
        `已连接节点 ${res.peer.node_name} (${res.peer.address})，延迟 ${res.peer.rtt_ms ?? 0} ms`
      );
    } catch (err) {
      setBannerError(extractApiError(err, "探测目标设备失败"));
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
  const localSnap = cluster?.local_telemetry;
  const onlinePeers = cluster?.peers.filter((p) => p.online) ?? [];

  return (
    <div className="workspace-column">
      <div className="page-header">
        <div>
          <h1 className="page-title">局域网算力协同与负载均衡</h1>
          <p className="page-subtitle">
            多台电脑共享空闲 WPS / Office 算力；本机繁忙或报错时自动防环路由至最优设备，批量任务多机并行加速
          </p>
        </div>
        <div className="row-inline">
          <button
            type="button"
            className="pill-btn tonal compact"
            onClick={() => void handleRunSelfCheck()}
            disabled={busyAction !== null}
          >
            {busyAction === "selfCheck" ? (
              <Loader2 size={14} className="spin" />
            ) : (
              <Activity size={14} />
            )}
            <span>{busyAction === "selfCheck" ? "自检中…" : "转换能力自检"}</span>
          </button>
          <button
            type="button"
            className="pill-btn tonal compact"
            onClick={() => void onRefresh()}
            disabled={loading}
          >
            <RefreshCw size={14} className={clsx(loading && "spin")} />
            <span>刷新拓扑</span>
          </button>
        </div>
      </div>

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

      {/* 本机节点概况 + 自检状态 */}
      <div className="cluster-summary-grid">
        <section className="surface-card" aria-label="本机节点状态">
          <div className="surface-card-header">
            <div className="row-inline">
              <Cpu size={18} />
              <h2 className="surface-card-title">本机节点 · {cluster?.node_name ?? "加载中"}</h2>
            </div>
            <span className={`status-pill ${cluster?.sharing_active ? "success" : "ready"}`}>
              <span>{cluster?.sharing_active ? "正在广播算力" : "仅本机 / 消费模式"}</span>
            </span>
          </div>
          <div className="kv-list">
            <div>
              局域网协同地址：
              <strong>
                {cluster?.local_ip
                  ? `${cluster.local_ip}:${cluster.peer_port}`
                  : `0.0.0.0:${cluster?.peer_port ?? 24569}`}
              </strong>
            </div>
            <div>
              实时负载：
              <strong>
                执行中 {localSnap?.in_flight ?? 0} · 排队 {localSnap?.queued_tasks ?? 0} · 预留租约{" "}
                {localSnap?.reserved_leases ?? 0}
              </strong>
            </div>
            <div>
              平均单文件耗时 (EWMA)：
              <strong>{localSnap ? `${localSnap.ewma_latency_ms} ms` : "—"}</strong>
            </div>
            <div>
              累计转换统计：
              <strong>
                本机 {localSnap?.total_handled_local ?? 0} 次 · 替同伴代转{" "}
                {localSnap?.total_handled_peer ?? 0} 次
              </strong>
            </div>
          </div>
        </section>

        <section className="surface-card" aria-label="本机引擎自检门禁">
          <div className="surface-card-header">
            <div className="row-inline">
              <Server size={18} />
              <h2 className="surface-card-title">广播准入自检报告</h2>
            </div>
            <span
              className={`status-pill ${
                selfCheck ? (selfCheck.passed ? "success" : "failed") : "ready"
              }`}
            >
              <span>
                {selfCheck ? (selfCheck.passed ? "自检通过" : "未通过") : "尚未自检"}
              </span>
            </span>
          </div>
          <div className="kv-list">
            <div>
              Word 导出验证：
              {selfCheck ? (
                selfCheck.word.available ? (
                  <strong className="ok-inline">
                    可用 ({selfCheck.word.prog_id} · {selfCheck.word.latency_ms ?? 0} ms)
                  </strong>
                ) : (
                  <span className="cell-error">{selfCheck.word.error ?? "不可用"}</span>
                )
              ) : (
                <span>开启共享算力时将自动执行真实导出验证</span>
              )}
            </div>
            <div>
              Excel 导出验证：
              {selfCheck ? (
                selfCheck.excel.available ? (
                  <strong className="ok-inline">
                    可用 ({selfCheck.excel.prog_id} · {selfCheck.excel.latency_ms ?? 0} ms)
                  </strong>
                ) : (
                  <span className="cell-error">{selfCheck.excel.error ?? "不可用"}</span>
                )
              ) : (
                <span>开启共享算力时将自动执行真实导出验证</span>
              )}
            </div>
            <div>
              门禁说明：
              <span>必须至少通过一项真实 `%PDF-` 导出验证后才允许向局域网广播算力</span>
            </div>
          </div>
        </section>
      </div>

      {/* 算力共享与智能路由策略 */}
      <section className="surface-card flush" aria-label="算力共享与调度开关">
        <div className="settings-rows">
          <label className="setting-row">
            <div>
              <div className="setting-label">开启共享本机算力（UDP 广播 + 协同服务 :24569）</div>
              <div className="setting-desc">
                开启时自动对本机 WPS / Office 进行真实导出自检；通过后允许局域网内其他设备在空闲时调用本机转换
              </div>
            </div>
            <span className="switch">
              <input
                type="checkbox"
                checked={cluster?.share_compute_enabled ?? false}
                onChange={(e) => void handleToggleShare(e.target.checked)}
                disabled={!cluster || busyAction === "share"}
              />
              <span className="switch-track" />
            </span>
          </label>

          <label className="setting-row">
            <div>
              <div className="setting-label">过载溢出与报错自动故障转移</div>
              <div className="setting-desc">
                允许将源文档发送到局域网协同设备，用于本机繁忙、引擎不可用或跨设备批量转换。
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

          <label className="setting-row">
            <div>
              <div className="setting-label">多文件批量任务跨设备并行分片（Scatter-Gather）</div>
              <div className="setting-desc">
                启用自动路由后可并行派发多个文件。关闭此项时，文件仍可逐个交给协同设备转换。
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

          <div className="setting-row">
            <div>
              <div className="setting-label">节点显示名称与共享排队上限</div>
              <div className="setting-desc">
                自定义本机在其他设备上展示的标识名，以及本机同时允许接纳的远端任务上限（1 - 10）
              </div>
            </div>
            <div className="row-inline">
              <input
                type="text"
                className="field-input"
                placeholder="节点名称"
                aria-label="本机节点名称"
                value={effectiveName}
                onChange={(e) => setNameDraft(e.target.value)}
                disabled={!cluster || busyAction === "meta"}
              />
              <input
                type="number"
                className="field-input narrow"
                min={1}
                max={10}
                aria-label="共享队列上限"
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

          <div className="setting-row">
            <div>
              <div className="setting-label">
                集群共享口令（HMAC-SHA256 鉴权 ·{" "}
                {cluster?.cluster_secret_configured ? "已启用" : "未设置，当前同网段免密互通"}）
              </div>
              <div className="setting-desc">
                设置相同口令的设备才能互相发现与派发任务，防止公共办公网未授权机器调用
              </div>
            </div>
            <div className="row-inline">
              <KeyRound size={15} />
              <input
                type="password"
                className="field-input"
                placeholder={cluster?.cluster_secret_configured ? "输入新口令覆盖…" : "设置共享口令（可选）"}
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
                应用口令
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
        </div>
      </section>

      {/* 局域网已发现设备实时矩阵 */}
      <section className="surface-card" aria-label="局域网设备列表">
        <div className="surface-card-header">
          <div>
            <h2 className="surface-card-title">
              局域网协同设备矩阵（在线 {onlinePeers.length} / 共 {cluster?.peers.length ?? 0} 台）
            </h2>
            <p className="surface-card-desc">
              同一局域网开启算力共享后将自动出现在下方；若企业路由器隔离了广播，可手动输入对方 IP 加入
            </p>
          </div>
          <div className="row-inline">
            <input
              type="text"
              className="field-input"
              placeholder="输入设备 IP，如 192.168.1.20"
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
              {busyAction === "probe" ? <Loader2 size={14} className="spin" /> : <Plus size={14} />}
              <span>探测并添加</span>
            </button>
          </div>
        </div>

        {cluster && cluster.seed_peers.length > 0 ? (
          <div className="seed-chips-bar">
            <span className="seed-chips-label">静态种子节点：</span>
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
          <div className="empty-placeholder">
            <Network size={28} style={{ opacity: 0.45, marginBottom: 8 }} />
            <div>暂未在局域网发现其他开启算力共享的 AlexPDF 设备</div>
            <div style={{ fontSize: 12.5, marginTop: 4 }}>
              请在其他电脑（如 B / C / D）打开「开启共享本机算力」，或在上方输入框直接填入对方局域网 IP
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
              return (
                <div
                  key={peer.node_id}
                  className={clsx("peer-node-card", !peer.online && "offline")}
                >
                  <div className="peer-node-top">
                    <div className="peer-node-title-wrap">
                      <Wifi size={15} className={peer.online ? "peer-wifi-ok" : "peer-wifi-off"} />
                      <span className="peer-node-name">{peer.node_name}</span>
                    </div>
                    <span className={`status-pill ${badge.tone}`}>
                      <span>{badge.label}</span>
                    </span>
                  </div>

                  <div className="peer-node-addr">
                    <span>{peer.address}</span>
                    <span>
                      {peer.rtt_ms !== null ? `RTT ${peer.rtt_ms} ms` : "广播发现"} · 评分{" "}
                      {peer.load_score_ms}
                    </span>
                  </div>

                  <div className="peer-engine-tags">
                    <span className={clsx("peer-cap-tag", peer.word_available ? "ok" : "off")}>
                      {peer.word_available ? <CheckCircle2 size={12} /> : <XCircle size={12} />}
                      <span>Word</span>
                    </span>
                    <span className={clsx("peer-cap-tag", peer.excel_available ? "ok" : "off")}>
                      {peer.excel_available ? <CheckCircle2 size={12} /> : <XCircle size={12} />}
                      <span>Excel</span>
                    </span>
                    <span className="peer-cap-tag neutral">
                      EWMA {peer.ewma_latency_ms} ms
                    </span>
                  </div>

                  <div className="peer-load-bar-wrap">
                    <div className="peer-load-bar-track">
                      <div className="peer-load-bar-fill" style={{ width: `${ratio}%` }} />
                    </div>
                    <div className="peer-load-meta">
                      <span>
                        队列压力 {totalLoad}/{peer.max_shared_queue}
                      </span>
                      <span>
                        协同成功 {peer.delegated_succeeded} · 失败 {peer.delegated_failed}
                      </span>
                    </div>
                  </div>
                </div>
              );
            })}
          </div>
        )}
      </section>
    </div>
  );
}
