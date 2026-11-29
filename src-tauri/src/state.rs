use crate::gateway::CallerScope;
use chrono::{DateTime, Local};
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};
use utoipa::ToSchema;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum TaskState {
  Pending,
  Processing,
  Completed,
  Failed,
  Cancelled,
}

impl TaskState {
  pub fn as_str(&self) -> &'static str {
    match self {
      Self::Pending => "pending",
      Self::Processing => "processing",
      Self::Completed => "completed",
      Self::Failed => "failed",
      Self::Cancelled => "cancelled",
    }
  }
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct FileResult {
  pub file: String,
  pub status: String,
  pub output: Option<String>,
  pub size: Option<u64>,
  #[schema(value_type = Option<u64>)]
  pub duration_ms: Option<u128>,
  pub error: Option<String>,
  /// 稳定的错误分类码，便于前端按类型展示文案。
  pub error_code: Option<String>,
  /// 实际完成本次文件转换的执行节点（如 `"本机"` 或 `"PC-B (192.168.1.20:24569)"`）。
  #[serde(default)]
  pub executed_by: Option<String>,
}

impl FileResult {
  pub fn is_success(&self) -> bool {
    self.status == "success"
  }

  /// 旧版历史可能在 skipped 项中记录了同名文件的路径。只有成功项发布过产物。
  pub fn published_output(&self) -> Option<&str> {
    self.output.as_deref().filter(|_| self.is_success())
  }
}

pub const MAX_IN_MEMORY_FINISHED_TASKS: usize = 200;
pub const FINISHED_TASK_TTL_SECS: i64 = 3600;

#[derive(Debug, Clone)]
pub struct TaskInfo {
  pub id: Uuid,
  pub(crate) source: CallerScope,
  pub status: TaskState,
  pub progress: u8,
  pub total_files: usize,
  pub completed_files: usize,
  pub current_file: Option<String>,
  pub results: Vec<FileResult>,
  pub error: Option<String>,
  pub error_code: Option<String>,
  pub started_at: DateTime<Local>,
  pub finished_at: Option<DateTime<Local>>,
  /// 终态快照已写入 SQLite 后置为 true，仅此类条目参与内存淘汰。
  pub persisted: bool,
  pub cancel_flag: Arc<AtomicBool>,
  /// 任务终态后回调的 URL（POST JSON）。失败会指数退避重试 3 次。
  pub webhook_url: Option<String>,
}

impl TaskInfo {
  pub fn new(id: Uuid, total_files: usize, source: CallerScope) -> Self {
    Self {
      id,
      source,
      status: TaskState::Pending,
      progress: 0,
      total_files,
      completed_files: 0,
      current_file: None,
      results: Vec::new(),
      error: None,
      error_code: None,
      started_at: Local::now(),
      finished_at: None,
      persisted: false,
      cancel_flag: Arc::new(AtomicBool::new(false)),
      webhook_url: None,
    }
  }

  pub fn is_cancelled(&self) -> bool {
    self.cancel_flag.load(Ordering::SeqCst)
  }

  /// 在任务结束时统一设置最终状态。若期间用户请求过取消，则覆盖为 Cancelled。
  pub fn finalize(&mut self, failed: usize) {
    self.progress = 100;
    self.finished_at = Some(Local::now());
    if self.cancel_flag.load(Ordering::SeqCst) {
      self.status = TaskState::Cancelled;
      if self.error.is_none() {
        self.error = Some("任务已取消".to_string());
        self.error_code = Some("cancelled".to_string());
      }
    } else if failed == 0 {
      self.status = TaskState::Completed;
    } else {
      self.status = TaskState::Failed;
    }
  }

  pub fn finalize_single(&mut self, result: FileResult) {
    let failed = !result.is_success();
    if failed && !self.is_cancelled() {
      self.error = result.error.clone();
      self.error_code = result.error_code.clone();
    }
    self.completed_files = 1;
    self.results = vec![result];
    self.finalize(usize::from(failed));
  }

  /// 单文件失败的终止：写入 error/code，再走 finalize。
  pub fn finalize_failed(&mut self, message: String, code: String) {
    self.error = Some(message);
    self.error_code = Some(code);
    self.finalize(1);
  }

  pub fn to_response(&self) -> TaskStatusResponse {
    TaskStatusResponse {
      task_id: self.id.to_string(),
      status: self.status.clone(),
      progress: self.progress,
      current_file: self.current_file.clone(),
      total_files: self.total_files,
      completed_files: self.completed_files,
      results: if self.results.is_empty() {
        None
      } else {
        Some(self.results.clone())
      },
      error: self.error.clone(),
      error_code: self.error_code.clone(),
      started_at: self.started_at.to_rfc3339(),
    }
  }
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TaskStatusResponse {
  pub task_id: String,
  pub status: TaskState,
  pub progress: u8,
  pub current_file: Option<String>,
  pub total_files: usize,
  pub completed_files: usize,
  /// 批量结果的下标对应原始请求中该文件或 URL 的位置。
  pub results: Option<Vec<FileResult>>,
  pub error: Option<String>,
  pub error_code: Option<String>,
  pub started_at: String,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum UpdateStatus {
  #[default]
  Idle,
  Downloading,
  Verifying,
  Ready,
  Launched,
  Cancelled,
  Failed,
}

#[derive(Debug, Clone, Default, Serialize, ToSchema)]
pub struct UpdateProgress {
  pub status: UpdateStatus,
  pub downloaded: u64,
  pub total: u64,
  pub installer_path: Option<String>,
  pub error: Option<String>,
  /// 客户端可据此判断是否为断点续传，UI 上做"续传中..."提示。
  pub is_resume: bool,
}

pub struct AppState {
  pub tasks: DashMap<Uuid, TaskInfo>,
  conversion_limit: Arc<Semaphore>,
  pub update_progress: Arc<Mutex<UpdateProgress>>,
  /// 取消下载的协作信号；下载循环在每个 chunk 后检查。
  pub update_cancel_flag: Arc<AtomicBool>,
  pub history: Arc<crate::history::HistoryStore>,
  pub cluster: Arc<crate::cluster::ClusterManager>,
  pub gateway: Arc<crate::gateway::GatewayManager>,
}

impl AppState {
  pub fn new() -> Self {
    Self::with_history(Arc::new(crate::history::HistoryStore::new()))
  }

  pub fn with_history(history: Arc<crate::history::HistoryStore>) -> Self {
    let conversion_limit = Arc::new(Semaphore::new(1));
    let desktop = crate::settings::read_desktop_settings();
    let cluster = crate::cluster::ClusterManager::new(desktop.cluster, conversion_limit.clone());
    let gateway = crate::gateway::GatewayManager::new(desktop.gateway, desktop.api_token);
    Self {
      tasks: DashMap::new(),
      conversion_limit,
      update_progress: Arc::new(Mutex::new(UpdateProgress::default())),
      update_cancel_flag: Arc::new(AtomicBool::new(false)),
      history,
      cluster,
      gateway,
    }
  }

  pub fn with_history_and_cluster(
    history: Arc<crate::history::HistoryStore>,
    conversion_limit: Arc<Semaphore>,
    cluster: Arc<crate::cluster::ClusterManager>,
  ) -> Self {
    let desktop = crate::settings::read_desktop_settings();
    let gateway = crate::gateway::GatewayManager::new(desktop.gateway, desktop.api_token);
    Self::with_components(history, conversion_limit, cluster, gateway)
  }

  pub fn with_components(
    history: Arc<crate::history::HistoryStore>,
    conversion_limit: Arc<Semaphore>,
    cluster: Arc<crate::cluster::ClusterManager>,
    gateway: Arc<crate::gateway::GatewayManager>,
  ) -> Self {
    Self {
      tasks: DashMap::new(),
      conversion_limit,
      update_progress: Arc::new(Mutex::new(UpdateProgress::default())),
      update_cancel_flag: Arc::new(AtomicBool::new(false)),
      history,
      cluster,
      gateway,
    }
  }

  pub fn create_task(&self, total_files: usize, source: CallerScope) -> Uuid {
    let id = Uuid::new_v4();
    self.tasks.insert(id, TaskInfo::new(id, total_files, source));
    id
  }

  pub fn get_cancel_flag(&self, id: Uuid) -> Option<Arc<AtomicBool>> {
    self.tasks.get(&id).map(|entry| entry.cancel_flag.clone())
  }

  /// 标记任务为取消并返回是否真正进行了状态切换。
  /// 若任务已完成 / 已失败 / 已取消，则只设置 flag 但不改变最终状态。
  pub fn request_cancel(&self, id: Uuid, caller: CallerScope) -> Option<bool> {
    let mut entry = self.tasks.get_mut(&id)?;
    if !caller.permits(entry.source) {
      return None;
    }
    entry.cancel_flag.store(true, Ordering::SeqCst);
    if matches!(entry.status, TaskState::Pending | TaskState::Processing) {
      entry.status = TaskState::Cancelled;
      entry.error = Some("任务已取消".to_string());
      entry.error_code = Some("cancelled".to_string());
      Some(true)
    } else {
      Some(false)
    }
  }

  pub fn update_task<F>(&self, id: Uuid, updater: F)
  where
    F: FnOnce(&mut TaskInfo),
  {
    if let Some(mut entry) = self.tasks.get_mut(&id) {
      updater(&mut entry);
    }
  }

  /// 优先从内存读取活跃或近期任务，若已被内存淘汰（或服务曾重启）则透明回源 SQLite 历史库。
  pub async fn resolve_task(&self, id: Uuid, caller: CallerScope) -> Option<TaskStatusResponse> {
    if let Some(task) = self.tasks.get(&id) {
      return caller.permits(task.source).then(|| task.to_response());
    }
    self.history.get(id, caller).await
  }

  /// 淘汰已落盘的超期或超量终态任务，绝不触碰 Pending / Processing 活跃任务。
  pub fn prune_finished_tasks(&self) {
    self.prune_finished_tasks_with_limits(
      Local::now(),
      FINISHED_TASK_TTL_SECS,
      MAX_IN_MEMORY_FINISHED_TASKS,
    );
  }

  pub fn prune_finished_tasks_with_limits(
    &self,
    now: DateTime<Local>,
    ttl_secs: i64,
    max_finished: usize,
  ) {
    let mut survivors: Vec<(Uuid, DateTime<Local>)> = Vec::new();
    let mut expired_ids: Vec<Uuid> = Vec::new();

    for entry in self.tasks.iter() {
      if !entry.persisted {
        continue;
      }
      if !matches!(
        entry.status,
        TaskState::Completed | TaskState::Failed | TaskState::Cancelled
      ) {
        continue;
      }
      let finished_at = entry.finished_at.unwrap_or(entry.started_at);
      if now.signed_duration_since(finished_at).num_seconds() >= ttl_secs {
        expired_ids.push(entry.id);
      } else {
        survivors.push((entry.id, finished_at));
      }
    }

    for id in expired_ids {
      self.tasks.remove(&id);
    }

    if survivors.len() > max_finished {
      survivors.sort_by_key(|(_, finished_at)| *finished_at);
      let excess = survivors.len() - max_finished;
      for (id, _) in survivors.into_iter().take(excess) {
        self.tasks.remove(&id);
      }
    }
  }

  /// 任务进入终态后调用：把当前快照异步写入历史文件，执行内存上限淘汰，并按需触发 webhook 回调。
  pub fn record_history(self: &Arc<Self>, id: Uuid) {
    let Some(task) = self.tasks.get(&id) else { return };
    let snapshot = task.to_response();
    let source = task.source;
    let webhook_url = task.webhook_url.clone();
    drop(task);
    let state = Arc::clone(self);
    tokio::spawn(async move {
      match state.history.append(&snapshot, source).await {
        Ok(()) => {
          state.update_task(id, |t| t.persisted = true);
          state.prune_finished_tasks();
        }
        Err(err) => tracing::error!(%id, %err, "历史写入失败，任务保留在内存"),
      }
      if let Some(url) = webhook_url {
        crate::webhook::deliver(&url, &snapshot).await;
      }
    });
  }

  pub async fn acquire_conversion_permit(&self) -> OwnedSemaphorePermit {
    self.conversion_limit
      .clone()
      .acquire_owned()
      .await
      .expect("conversion permit")
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use chrono::Duration as ChronoDuration;

  #[tokio::test]
  async fn retains_completed_task_when_database_cannot_be_opened() {
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(AppState::with_history(Arc::new(
      crate::history::HistoryStore::with_path(dir.path().to_owned())
    )));
    let id = state.create_task(1, CallerScope::LocalControl);
    state.update_task(id, |task| task.finalize(0));
    state.record_history(id);
    tokio::task::yield_now().await;
    assert!(!state.tasks.get(&id).unwrap().persisted);
    state.prune_finished_tasks_with_limits(Local::now(), 0, 0);
    assert_eq!(state.resolve_task(id, CallerScope::LocalControl).await.unwrap().status, TaskState::Completed);
  }

  #[tokio::test]
  async fn evicts_persisted_finished_tasks_while_preserving_active_and_sqlite_fallback() {
    let dir = std::env::temp_dir().join(format!("alexpdf-state-test-{}", Uuid::new_v4()));
    let store = Arc::new(crate::history::HistoryStore::with_path(dir.join("history.sqlite")));
    let state = Arc::new(AppState::with_history(store));

    let active_pending = state.create_task(1, CallerScope::LocalControl);
    let active_processing = state.create_task(1, CallerScope::LocalControl);
    state.update_task(active_processing, |t| t.status = TaskState::Processing);

    let unpersisted_done = state.create_task(1, CallerScope::LocalControl);
    state.update_task(unpersisted_done, |t| t.finalize(0));

    let base_now = Local::now();
    let expired_done = state.create_task(1, CallerScope::LocalControl);
    state.update_task(expired_done, |t| {
      t.finalize(0);
      t.finished_at = Some(base_now - ChronoDuration::seconds(120));
      t.persisted = true;
    });
    let expired_snapshot = state.tasks.get(&expired_done).unwrap().to_response();
    state.history.append(&expired_snapshot, CallerScope::LocalControl).await.unwrap();

    let old_done = state.create_task(1, CallerScope::LocalControl);
    state.update_task(old_done, |t| {
      t.finalize(0);
      t.finished_at = Some(base_now - ChronoDuration::seconds(20));
      t.persisted = true;
    });
    let old_snapshot = state.tasks.get(&old_done).unwrap().to_response();
    state.history.append(&old_snapshot, CallerScope::LocalControl)
      .await.unwrap();

    let recent_done = state.create_task(1, CallerScope::LocalControl);
    state.update_task(recent_done, |t| {
      t.finalize(0);
      t.finished_at = Some(base_now - ChronoDuration::seconds(5));
      t.persisted = true;
    });
    let recent_snapshot = state.tasks.get(&recent_done).unwrap().to_response();
    state.history.append(&recent_snapshot, CallerScope::LocalControl)
      .await.unwrap();

    // TTL = 60s（淘汰 expired_done），且最多保留 1 条已落盘终态（淘汰较旧的 old_done，保留 recent_done）。
    state.prune_finished_tasks_with_limits(base_now, 60, 1);

    assert!(state.tasks.contains_key(&active_pending));
    assert!(state.tasks.contains_key(&active_processing));
    assert!(state.tasks.contains_key(&unpersisted_done));
    assert!(state.tasks.contains_key(&recent_done));
    assert!(!state.tasks.contains_key(&expired_done));
    assert!(!state.tasks.contains_key(&old_done));

    // 已从内存淘汰的任务仍可通过 resolve_task 透明回源 SQLite。
    let fallback = state.resolve_task(expired_done, CallerScope::LocalControl).await.expect("fallback from sqlite");
    assert_eq!(fallback.status, TaskState::Completed);

    let _ = std::fs::remove_dir_all(&dir);
  }
}
