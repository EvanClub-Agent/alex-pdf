//! 局域网 API 网关模式（LIMS 数据面隔离 + 暂存清理）与零入站端口反向连接（Worker Pull）端到端集成测试。

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::Local;
use reqwest::multipart::{Form, Part};
use reqwest::{Method, StatusCode};
use tokio::sync::Semaphore;
use uuid::Uuid;

use alexpdf::cluster::reachability::diagnose_inbound_reachability;
use alexpdf::cluster::types::ClusterConfig;
use alexpdf::cluster::{BoxFuture, ClusterManager, ConversionBackend};
use alexpdf::gateway::{CallerScope, GatewayConfig, GatewayManager};
use alexpdf::history::HistoryStore;
use alexpdf::state::{AppState, FileResult, TaskState};
use alexpdf::wps_com::types::{
  CapabilitySelfCheckReport, ConversionError, ConversionResult, DocumentKind, Engine,
  EngineSelfCheckItem,
};

#[derive(Clone)]
enum MockWorkerMode {
  Healthy { delay_ms: u64, tag: &'static str },
  Unavailable,
  PowerCutMidJob { entered: Arc<tokio::sync::Notify> },
}

struct MockBackend {
  word_ok: bool,
  excel_ok: bool,
  mode: MockWorkerMode,
  calls: Arc<AtomicUsize>,
  engines_seen: std::sync::Mutex<Vec<Option<Engine>>>,
}

impl MockBackend {
  fn new(word_ok: bool, excel_ok: bool, mode: MockWorkerMode) -> (Arc<Self>, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    (
      Arc::new(Self {
        word_ok,
        excel_ok,
        mode,
        calls: Arc::clone(&calls),
        engines_seen: Default::default(),
      }),
      calls,
    )
  }
}

impl ConversionBackend for MockBackend {
  fn quick_probe(&self, _engine: Engine, kind: DocumentKind) -> bool {
    match kind {
      DocumentKind::Word => self.word_ok,
      DocumentKind::Excel => self.excel_ok,
    }
  }

  fn self_check<'a>(
    &'a self,
    _engine: Engine,
    _permit_pool: &'a Arc<Semaphore>,
  ) -> BoxFuture<'a, CapabilitySelfCheckReport> {
    let w = self.word_ok;
    let e = self.excel_ok;
    Box::pin(async move {
      CapabilitySelfCheckReport {
        passed: w || e,
        word: EngineSelfCheckItem {
          kind: "word".into(),
          available: w,
          prog_id: w.then(|| "Mock.Word".into()),
          latency_ms: w.then_some(50),
          error: (!w).then(|| "无 Word".into()),
        },
        excel: EngineSelfCheckItem {
          kind: "excel".into(),
          available: e,
          prog_id: e.then(|| "Mock.Excel".into()),
          latency_ms: e.then_some(50),
          error: (!e).then(|| "无 Excel".into()),
        },
        checked_at: Local::now().to_rfc3339(),
      }
    })
  }

  fn convert_file<'a>(
    &'a self,
    _kind: DocumentKind,
    engine: Option<Engine>,
    input: &'a Path,
    output: &'a Path,
    _timeout_secs: u64,
    _cancel: Option<Arc<AtomicBool>>,
  ) -> BoxFuture<'a, Result<ConversionResult, ConversionError>> {
    self.calls.fetch_add(1, Ordering::SeqCst);
    self.engines_seen.lock().unwrap().push(engine);
    let mode = self.mode.clone();
    let in_buf = input.to_path_buf();
    let out_buf = output.to_path_buf();
    Box::pin(async move {
      match mode {
        MockWorkerMode::Healthy { delay_ms, tag } => {
          if delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
          }
          if let Some(p) = out_buf.parent() {
            tokio::fs::create_dir_all(p).await?;
          }
          let pdf = format!("%PDF-1.7\n% rendered by {}\n%%EOF\n", tag);
          tokio::fs::write(&out_buf, pdf.as_bytes()).await?;
          Ok(ConversionResult {
            input: in_buf,
            output: out_buf,
            file_size: pdf.len() as u64,
            duration_ms: delay_ms.max(5) as u128,
          })
        }
        MockWorkerMode::Unavailable => {
          Err(ConversionError::ComUnavailable("模拟无本地 Office".into()))
        }
        MockWorkerMode::PowerCutMidJob { entered } => {
          entered.notify_waiters();
          futures_util::future::pending().await
        }
      }
    })
  }
}

fn build_state(
  name: &str,
  secret: Option<&str>,
  auto_route: bool,
  backend: Arc<dyn ConversionBackend>,
  dir: &Path,
  token: Option<&str>,
) -> Arc<AppState> {
  let cfg = ClusterConfig {
    node_id: Uuid::new_v4().to_string(),
    node_name: name.to_string(),
    share_compute_enabled: false,
    auto_route_enabled: auto_route,
    parallel_batch_enabled: true,
    peer_port: 0,
    max_shared_queue: 3,
    cluster_secret: secret.map(String::from),
    seed_peers: Vec::new(),
    worker_pull_enabled: false,
    worker_gateway_url: None,
  };
  let permit = Arc::new(Semaphore::new(1));
  let cluster = ClusterManager::with_backend(cfg, Arc::clone(&permit), backend, "127.0.0.1");
  let gw_cfg = GatewayConfig {
    enabled: false,
    port: 0,
    spool_ttl_secs: 3600,
  };
  let spool = dir.join(format!("spool-{}", name));
  let gateway = GatewayManager::with_options(gw_cfg, token.map(String::from), "127.0.0.1", spool);
  let history = Arc::new(HistoryStore::with_path(
    dir.join(format!("history-{}.sqlite", name)),
  ));
  Arc::new(AppState::with_components(history, permit, cluster, gateway))
}

#[tokio::test]
async fn gateway_enforces_token_strength_route_isolation_and_spool_sandbox_cleanup() {
  let dir = tempfile::tempdir().unwrap();
  let (backend, _) = MockBackend::new(
    true,
    true,
    MockWorkerMode::Healthy {
      delay_ms: 5,
      tag: "Gateway-Local",
    },
  );

  // 1. 未设置强令牌或令牌少于 16 位时禁止开启网关
  let state = build_state("GW-1", None, false, backend, dir.path(), Some("short-token"));
  let err = state
    .gateway
    .activate(Arc::clone(&state))
    .await
    .expect_err("short token must be rejected");
  assert!(err.contains("16"));

  let strong_token = "lims-prod-bearer-token-0123456789";
  state
    .gateway
    .set_api_token(Some(strong_token.to_string()))
    .unwrap();
  let port = state.gateway.activate(Arc::clone(&state)).await.unwrap();
  let base = format!("http://127.0.0.1:{}", port);

  // 网关激活期间不允许停用 API 令牌
  assert!(state.gateway.set_api_token(None).is_err());

  let client = reqwest::Client::new();

  // 2. 健康探针可用，管理面路由在网关上物理不存在（404），浏览器跨域请求被拦截（403）
  let health = client.get(format!("{}/health", base)).send().await.unwrap();
  assert_eq!(health.status(), reqwest::StatusCode::OK);

  // An invalid TTL or occupied replacement port must preserve the serving listener.
  let busy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
  let busy_port = busy.local_addr().unwrap().port();
  for ttl in [100, 3600] {
    assert!(state.gateway.update_config(state.clone(), None, Some(busy_port), Some(ttl)).await.is_err());
    assert_eq!(state.gateway.status_response().bind_port, port);
    assert!(client.get(format!("{base}/health")).send().await.unwrap().status().is_success());
  }

  for forbidden_admin in ["/api/settings", "/api/cluster/status", "/api/update/check"] {
    let r = client
      .get(format!("{}{}", base, forbidden_admin))
      .bearer_auth(strong_token)
      .send()
      .await
      .unwrap();
    assert_eq!(r.status(), reqwest::StatusCode::NOT_FOUND);
  }

  let browser_req = client
    .get(format!("{}/api/queue", base))
    .header("Origin", "https://evil.example")
    .bearer_auth(strong_token)
    .send()
    .await
    .unwrap();
  assert_eq!(browser_req.status(), reqwest::StatusCode::FORBIDDEN);

  // 3. 缺少或错误的 Bearer Token 返回 401
  let unauth = client
    .get(format!("{}/api/queue", base))
    .send()
    .await
    .unwrap();
  assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

  let bad_auth = client
    .get(format!("{}/api/queue", base))
    .bearer_auth("wrong-bearer-token-0123456789abcdef")
    .send()
    .await
    .unwrap();
  assert_eq!(bad_auth.status(), reqwest::StatusCode::UNAUTHORIZED);

  // 4. 同步 `?response=file` 直接返回 PDF 流，且暂存目录零残留
  let form_stream = Form::new()
    .text("output_folder", dir.path().join("outside-escape").display().to_string())
    .part("file", Part::bytes(b"lims sample".to_vec()).file_name("coa.docx"));
  let stream_resp = client
    .post(format!("{}/api/convert?response=file", base))
    .bearer_auth(strong_token)
    .multipart(form_stream)
    .send()
    .await
    .unwrap();
  assert_eq!(stream_resp.status(), reqwest::StatusCode::OK);
  let pdf_bytes = stream_resp.bytes().await.unwrap();
  assert!(pdf_bytes.starts_with(b"%PDF-"));
  assert!(
    !dir.path().join("outside-escape").exists(),
    "gateway must ignore client-supplied output_folder"
  );
  assert_eq!(
    std::fs::read_dir(state.gateway.spool_root()).unwrap().count(),
    0,
    "response=file must clean up spool directory immediately"
  );

  // 5. JSON / 异步模式产物隔离在 gateway-spool 下，调用 `GET /api/result/:id?cleanup=true` 即时阅后即焚
  let escape_dir = dir.path().join("should-never-be-created");
  let form_json = Form::new()
    .text("output_folder", escape_dir.display().to_string())
    .part("file", Part::bytes(b"lims report".to_vec()).file_name("report.docx"));
  let json_resp: serde_json::Value = client
    .post(format!("{}/api/convert", base))
    .bearer_auth(strong_token)
    .multipart(form_json)
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
  assert_eq!(json_resp["success"], true);
  assert!(!escape_dir.exists());
  let task_id = json_resp["task_id"].as_str().unwrap();
  assert_eq!(std::fs::read_dir(state.gateway.spool_root()).unwrap().count(), 1);

  let downloaded = client
    .get(format!("{}/api/result/{}?cleanup=true", base, task_id))
    .bearer_auth(strong_token)
    .send()
    .await
    .unwrap();
  assert_eq!(downloaded.status(), reqwest::StatusCode::OK);
  assert!(downloaded.bytes().await.unwrap().starts_with(b"%PDF-"));
  assert_eq!(
    std::fs::read_dir(state.gateway.spool_root()).unwrap().count(),
    0,
    "cleanup=true must purge task spool directory"
  );

  // 6. 未传 cleanup=true 的过期暂存目录由 TTL sweeper 回收
  let form_ttl = Form::new().part("file", Part::bytes(b"ttl".to_vec()).file_name("ttl.docx"));
  let _ = client
    .post(format!("{}/api/convert", base))
    .bearer_auth(strong_token)
    .multipart(form_ttl)
    .send()
    .await
    .unwrap();
  assert_eq!(std::fs::read_dir(state.gateway.spool_root()).unwrap().count(), 1);
  let running = state.create_task(1, CallerScope::LanGateway);
  let running_dir = state.gateway.ensure_task_spool_dir(running).unwrap();
  assert_eq!(state.gateway.sweep_spool_older_than(&state, Duration::ZERO), 1);
  assert!(running_dir.exists());
  state.update_task(running, |t| t.finalize(0));
  assert_eq!(state.gateway.sweep_spool_older_than(&state, Duration::ZERO), 1);
  assert_eq!(std::fs::read_dir(state.gateway.spool_root()).unwrap().count(), 0);

  state.gateway.deactivate().await;
}

#[tokio::test]
async fn gateway_task_access_is_scoped_in_memory_and_after_restart() {
  let dir = tempfile::tempdir().unwrap();
  let (backend, _) = MockBackend::new(true, true, MockWorkerMode::Healthy { delay_ms: 0, tag: "local" });
  let token = "test-gateway-access-token";
  let start_state = || build_state("scope", None, false, backend.clone(), dir.path(), Some(token));
  let state = start_state();
  let port = state.gateway.activate(state.clone()).await.unwrap();
  let base = format!("http://127.0.0.1:{port}/api");
  let client = reqwest::Client::new();
  let request = |method, base: &str, path: &str| {
    client.request(method, format!("{base}/{path}")).bearer_auth(token)
  };

  let local = state.create_task(1, CallerScope::LocalControl);
  let gateway = state.create_task(1, CallerScope::LanGateway);
  let queue: serde_json::Value = request(Method::GET, &base, "queue")
    .send().await.unwrap().json().await.unwrap();
  assert_eq!(queue["counts"]["pending"], 1);
  assert_eq!(queue["active"].as_array().unwrap().len(), 1);
  assert_eq!(queue["active"][0]["task_id"], gateway.to_string());
  let cancel = request(Method::POST, &base, &format!("cancel/{local}")).send().await.unwrap();
  assert_eq!(cancel.status(), StatusCode::NOT_FOUND);
  assert!(!state.get_cancel_flag(local).unwrap().load(Ordering::SeqCst));
  let cancel: serde_json::Value = request(Method::POST, &base, &format!("cancel/{gateway}"))
    .send().await.unwrap().json().await.unwrap();
  assert_eq!(cancel["cancelled"], true);

  let local_pdf = dir.path().join("desktop.pdf");
  std::fs::write(&local_pdf, b"%PDF-1.7 desktop").unwrap();
  let local_result = FileResult {
    file: "desktop.docx".into(), status: "success".into(),
    output: Some(local_pdf.to_str().unwrap().to_owned()), size: None, duration_ms: None,
    error: None, error_code: None, executed_by: None,
  };
  state.update_task(local, |task| task.finalize_single(local_result.clone()));
  state.record_history(local);

  // 即便网关自己的任务错误地登记了桌面路径，也不能读取或清理那份文件。
  let misplaced = state.create_task(1, CallerScope::LanGateway);
  state.update_task(misplaced, |task| task.finalize_single(local_result));
  let misplaced_pdf = request(Method::GET, &base, &format!("result/{misplaced}?cleanup=true"))
    .send().await.unwrap();
  assert_eq!(misplaced_pdf.status(), StatusCode::FORBIDDEN);
  assert!(local_pdf.is_file());

  let form = Form::new().part("file", Part::bytes(b"lims".to_vec()).file_name("lims.docx"));
  let submitted: serde_json::Value = request(Method::POST, &base, "convert").multipart(form)
    .send().await.unwrap().json().await.unwrap();
  let submitted = Uuid::parse_str(submitted["task_id"].as_str().unwrap()).unwrap();
  tokio::time::timeout(Duration::from_secs(5), async {
    while state.history.get(submitted, CallerScope::LanGateway).await.is_none()
      || state.history.get(local, CallerScope::LocalControl).await.is_none()
    {
      tokio::task::yield_now().await;
    }
  }).await.unwrap();

  // 第二个实例打开同一历史库，任务表为空，覆盖服务重启后的所有读写入口。
  let reopened = start_state();
  let new_port = reopened.gateway.activate(reopened.clone()).await.unwrap();
  let after_restart = format!("http://127.0.0.1:{new_port}/api");
  for api in [&base, &after_restart] {
    for (method, path) in [
      (Method::GET, format!("status/{local}")),
      (Method::GET, format!("tasks/{local}/report.csv")),
      (Method::GET, format!("result/{local}?cleanup=true")),
      (Method::POST, format!("cancel/{local}")),
    ] {
      assert_eq!(request(method, api, &path).send().await.unwrap().status(), StatusCode::NOT_FOUND);
    }
    for path in [format!("status/{submitted}"), format!("tasks/{submitted}/report.csv"), format!("result/{submitted}")] {
      assert_eq!(request(Method::GET, api, &path).send().await.unwrap().status(), StatusCode::OK);
    }
  }
  let queue: serde_json::Value = request(Method::GET, &after_restart, "queue")
    .send().await.unwrap().json().await.unwrap();
  assert_eq!(queue["counts"]["completed"], 1);
  assert!(queue["active"].as_array().unwrap().is_empty());
  assert_eq!(reopened.resolve_task(local, CallerScope::LocalControl).await.unwrap().status, TaskState::Completed);
  assert!(local_pdf.is_file());
  state.gateway.deactivate().await;
  reopened.gateway.deactivate().await;
}

#[tokio::test]
async fn worker_routes_require_a_cluster_secret_independently_of_lims_access() {
  let dir = tempfile::tempdir().unwrap();
  let (backend, _) = MockBackend::new(true, true, MockWorkerMode::Healthy { delay_ms: 0, tag: "local" });
  let token = "test-independent-lims-token";
  let state = build_state("gateway", None, false, backend.clone(), dir.path(), Some(token));
  let worker = build_state("worker", None, false, backend, dir.path(), None);
  let port = state.gateway.activate(state.clone()).await.unwrap();
  let url = format!("http://127.0.0.1:{port}");
  let client = reqwest::Client::new();
  let job = Uuid::new_v4();
  let secret = "test-worker-secret";

  for configured in [false, true] {
    if configured {
      state.cluster.update_config(None, None, None, None, None, Some(Some(secret.into())), None, false)
        .await.unwrap();
    }
    for (method, path) in [
      (Method::POST, "poll".to_string()), (Method::GET, format!("jobs/{job}/input")),
      (Method::POST, format!("jobs/{job}/heartbeat")), (Method::POST, format!("jobs/{job}/result")),
    ] {
      let res = client.request(method, format!("{url}/api/gateway/worker/{path}"))
        .bearer_auth(token).header(alexpdf::cluster::types::HDR_ORIGIN_NODE, worker.cluster.node_id())
        .send().await.unwrap();
      let expected = if configured { StatusCode::UNAUTHORIZED } else { StatusCode::SERVICE_UNAVAILABLE };
      assert_eq!(res.status(), expected, "{path}");
    }
    let res = client.get(format!("{url}/api/queue")).bearer_auth(token).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(state.cluster.peer_views().is_empty());
  }

  let err = worker.cluster.update_worker_pull_config(Some(true), Some(url.clone())).await.unwrap_err();
  assert!(err.contains("集群口令"));
  assert!(!worker.cluster.is_worker_pull_active());

  worker.cluster.update_config(None, None, None, None, None, Some(Some(secret.into())), None, false)
    .await.unwrap();
  worker.cluster.update_worker_pull_config(Some(true), Some(url.clone())).await.unwrap();
  assert!(worker.cluster.is_worker_pull_active());
  worker.cluster.update_config(None, None, None, None, None, Some(None), None, false).await.unwrap();
  assert!(!worker.cluster.is_worker_pull_active());
  assert!(!worker.cluster.current_config().worker_pull_enabled);

  state.cluster.update_config(None, None, None, None, None, Some(None), None, false).await.unwrap();
  worker.cluster.update_config(None, None, None, None, None, Some(Some(secret.into())), None, false)
    .await.unwrap();
  assert!(worker.cluster.update_worker_pull_config(Some(true), Some(url)).await.is_err());
  assert!(!worker.cluster.is_worker_pull_active());
  state.gateway.deactivate().await;
}

#[tokio::test]
async fn zero_inbound_outbound_workers_handle_lims_batch_across_firewalls() {
  let dir = tempfile::tempdir().unwrap();
  let token = "lims-gateway-secret-token-9876543210";

  // 网关机 A 本身无 Office/WPS 引擎！完全依靠两台 0 入站端口的员工电脑 B / C 反向连接提供算力
  let (gw_backend, gw_calls) = MockBackend::new(false, false, MockWorkerMode::Unavailable);
  let (wb_backend, wb_calls) = MockBackend::new(
    true,
    true,
    MockWorkerMode::Healthy {
      delay_ms: 40,
      tag: "Employee-PC-B",
    },
  );
  let (wc_backend, wc_calls) = MockBackend::new(
    true,
    true,
    MockWorkerMode::Healthy {
      delay_ms: 40,
      tag: "Employee-PC-C",
    },
  );
  let (rogue_backend, _) = MockBackend::new(
    true,
    true,
    MockWorkerMode::Healthy {
      delay_ms: 5,
      tag: "Rogue",
    },
  );

  let gw_state = build_state(
    "LIMS-Gateway-A",
    Some("cnas-lab-hmac"),
    true,
    gw_backend,
    dir.path(),
    Some(token),
  );
  let worker_b = build_state(
    "Employee-B",
    Some("cnas-lab-hmac"),
    false,
    wb_backend.clone(),
    dir.path(),
    None,
  );
  let worker_c = build_state(
    "Employee-C",
    Some("cnas-lab-hmac"),
    false,
    wc_backend.clone(),
    dir.path(),
    None,
  );
  let rogue_worker = build_state(
    "Employee-Rogue",
    Some("wrong-hmac"),
    false,
    rogue_backend,
    dir.path(),
    None,
  );

  let gw_port = gw_state.gateway.activate(Arc::clone(&gw_state)).await.unwrap();
  let gw_url = format!("http://127.0.0.1:{}", gw_port);

  // 口令错误的反向节点握手即被拒绝
  assert!(rogue_worker
    .cluster
    .update_worker_pull_config(Some(true), Some(gw_url.clone()))
    .await
    .is_err());

  // 员工电脑 B、C 仅开启「免防火墙反向连接模式」（share_compute_enabled 保持 false，0 监听端口！）
  worker_b
    .cluster
    .update_worker_pull_config(Some(true), Some(gw_url.clone()))
    .await
    .unwrap();
  worker_c
    .cluster
    .update_worker_pull_config(Some(true), Some(gw_url.clone()))
    .await
    .unwrap();
  assert!(!worker_b.cluster.is_sharing_active());
  assert!(!worker_c.cluster.is_sharing_active());

  // 等待 B、C 进入长轮询挂起就绪态
  tokio::time::sleep(Duration::from_millis(80)).await;
  assert_eq!(gw_state.cluster.status_response().peers.len(), 2);

  // LIMS 客户端向网关提交 6 份检测报告批量转换，并显式指定 engine=office
  let mut form = Form::new();
  for i in 0..6 {
    form = form.part(
      "files",
      Part::bytes(format!("report {}", i).into_bytes()).file_name(format!("lims_{}.docx", i)),
    );
  }

  let client = reqwest::Client::new();
  let batch_res: serde_json::Value = client
    .post(format!("{}/api/convert-batch?engine=office", gw_url))
    .bearer_auth(token)
    .multipart(form)
    .send()
    .await
    .unwrap()
    .error_for_status()
    .unwrap()
    .json()
    .await
    .unwrap();

  assert_eq!(batch_res["succeeded"], 6, "{batch_res}");
  assert_eq!(gw_calls.load(Ordering::SeqCst), 0);
  assert_eq!(
    wb_calls.load(Ordering::SeqCst) + wc_calls.load(Ordering::SeqCst),
    6
  );

  let mut executors = HashSet::new();
  let task_id = batch_res["task_id"].as_str().unwrap();
  for (idx, item) in batch_res["results"].as_array().unwrap().iter().enumerate() {
    let exec = item["executed_by"].as_str().unwrap().to_string();
    assert!(exec.contains("反向连接"), "unexpected executor label: {}", exec);
    executors.insert(exec);

    let pdf = client
      .get(format!(
        "{}/api/result/{}?index={}&cleanup=true",
        gw_url, task_id, idx
      ))
      .bearer_auth(token)
      .send()
      .await
      .unwrap()
      .bytes()
      .await
      .unwrap();
    assert!(pdf.starts_with(b"%PDF-"));
    assert!(pdf.windows(5).any(|w| w == b"%%EOF"));
  }
  assert_eq!(
    executors.len(),
    2,
    "expected batch work to distribute across both outbound workers B & C"
  );

  for seen in [
    wb_backend.engines_seen.lock().unwrap().clone(),
    wc_backend.engines_seen.lock().unwrap().clone(),
  ] {
    assert!(seen.into_iter().all(|e| e == Some(Engine::Office)));
  }

  worker_b.cluster.deactivate_worker_pull().await;
  worker_c.cluster.deactivate_worker_pull().await;
  gw_state.gateway.deactivate().await;
}

#[tokio::test]
async fn outbound_worker_power_loss_is_detected_by_heartbeat_watchdog_and_rerouted() {
  let dir = tempfile::tempdir().unwrap();
  let token = "lims-watchdog-bearer-token-1234567890";
  let b_entered = Arc::new(tokio::sync::Notify::new());

  let (gw_backend, _) = MockBackend::new(false, false, MockWorkerMode::Unavailable);
  let (wb_backend, wb_calls) = MockBackend::new(
    true,
    true,
    MockWorkerMode::PowerCutMidJob {
      entered: Arc::clone(&b_entered),
    },
  );
  let (wc_backend, wc_calls) = MockBackend::new(
    true,
    true,
    MockWorkerMode::Healthy {
      delay_ms: 15,
      tag: "Rescue-Worker-C",
    },
  );

  let gw_state = build_state("Gateway-A", Some("watchdog-test-cluster"), true, gw_backend, dir.path(), Some(token));
  gw_state.cluster.set_liveness_timings(
    Duration::from_millis(60),
    Duration::from_millis(60),
    Duration::from_millis(300),
  );
  let gw_port = gw_state.gateway.activate(Arc::clone(&gw_state)).await.unwrap();
  let gw_url = format!("http://127.0.0.1:{}", gw_port);

  let worker_b = build_state("Worker-B-Dead", Some("watchdog-test-cluster"), false, wb_backend, dir.path(), None);
  worker_b.cluster.set_liveness_timings(
    Duration::from_millis(60),
    Duration::from_millis(60),
    Duration::from_millis(300),
  );
  worker_b
    .cluster
    .update_worker_pull_config(Some(true), Some(gw_url.clone()))
    .await
    .unwrap();
  tokio::time::sleep(Duration::from_millis(50)).await;

  // 当 B 领到任务进入转换后，模拟 B 突然断电（停止心跳与长轮询），同时救援节点 C 在线接管
  let worker_c = build_state("Worker-C-Alive", Some("watchdog-test-cluster"), false, wc_backend, dir.path(), None);
  worker_c.cluster.set_liveness_timings(
    Duration::from_millis(60),
    Duration::from_millis(60),
    Duration::from_millis(300),
  );

  let b_clone = Arc::clone(&worker_b);
  let c_clone = Arc::clone(&worker_c);
  let gw_url_bg = gw_url.clone();
  tokio::spawn(async move {
    b_entered.notified().await;
    b_clone.cluster.deactivate_worker_pull().await;
    c_clone
      .cluster
      .update_worker_pull_config(Some(true), Some(gw_url_bg))
      .await
      .unwrap();
  });

  let start = std::time::Instant::now();
  let form = Form::new().part("file", Part::bytes(b"urgent".to_vec()).file_name("urgent.docx"));
  let resp: serde_json::Value = reqwest::Client::new()
    .post(format!("{}/api/convert", gw_url))
    .bearer_auth(token)
    .multipart(form)
    .send()
    .await
    .unwrap()
    .error_for_status()
    .unwrap()
    .json()
    .await
    .unwrap();

  assert!(start.elapsed() < Duration::from_secs(3));
  assert_eq!(resp["success"], true);
  assert!(resp["executed_by"]
    .as_str()
    .unwrap()
    .contains("Worker-C-Alive"));
  assert_eq!(wb_calls.load(Ordering::SeqCst), 1);
  assert_eq!(wc_calls.load(Ordering::SeqCst), 1);

  worker_c.cluster.deactivate_worker_pull().await;
  gw_state.gateway.deactivate().await;
}

#[tokio::test]
async fn peer_assisted_inbound_reachability_distinguishes_open_and_blocked_ports() {
  let dir = tempfile::tempdir().unwrap();
  let (ba, _) = MockBackend::new(
    true,
    true,
    MockWorkerMode::Healthy {
      delay_ms: 5,
      tag: "A",
    },
  );
  let (bb, _) = MockBackend::new(
    true,
    true,
    MockWorkerMode::Healthy {
      delay_ms: 5,
      tag: "B",
    },
  );

  let state_a = build_state("Node-A", Some("probe-key"), false, ba, dir.path(), None);
  let state_b = build_state("Node-B", Some("probe-key"), false, bb, dir.path(), None);
  state_a.cluster.activate_sharing(false).await.unwrap();
  state_b.cluster.activate_sharing(false).await.unwrap();

  state_b
    .cluster
    .probe_peer_manually(&format!("127.0.0.1:{}", state_a.cluster.peer_port()))
    .await
    .unwrap();

  // 1. B 的 24569 协同端口真实可达，A 回拨探测返回 true
  let ok_report =
    diagnose_inbound_reachability(&state_b.cluster, false, 24570).await;
  assert_eq!(ok_report.peer_inbound_reachable, Some(true));

  // 2. 模拟网关端口被防火墙阻断（传入一个未监听的随机空闲端口号），A 回拨探测准确返回 false
  let closed_port = {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
  };
  let blocked_report =
    diagnose_inbound_reachability(&state_b.cluster, true, closed_port).await;
  assert_eq!(blocked_report.peer_inbound_reachable, Some(true));
  assert_eq!(blocked_report.gateway_inbound_reachable, Some(false));
  assert!(blocked_report.summary.contains("拦截"));

  // An offline helper gives no callback evidence for either enabled port.
  state_a.cluster.deactivate_sharing().await;
  let unknown = diagnose_inbound_reachability(&state_b.cluster, true, closed_port).await;
  assert_eq!(unknown.gateway_inbound_reachable, None);
  assert_eq!(unknown.peer_inbound_reachable, None);
  assert!(unknown.verified_by_peer.is_none());
  assert!(!unknown.summary.contains("畅通"));

  state_b.cluster.deactivate_sharing().await;
}
