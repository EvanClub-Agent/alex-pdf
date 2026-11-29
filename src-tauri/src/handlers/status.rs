use std::sync::Arc;

use axum::{
  extract::{Path, Query, State},
  http::{header, StatusCode},
  response::IntoResponse,
  Extension, Json,
};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use crate::gateway::CallerScope;
use crate::state::{AppState, TaskStatusResponse};

#[utoipa::path(
  get,
  path = "/api/status/{task_id}",
  tag = "tasks",
  params(("task_id" = String, Path, description = "Task UUID")),
  responses(
    (status = 200, description = "任务状态", body = TaskStatusResponse),
    (status = 404, description = "任务不存在"),
  )
)]
pub async fn get_status(
  Extension(scope): Extension<CallerScope>,
  Path(task_id): Path<String>,
  State(state): State<Arc<AppState>>,
) -> Result<Json<TaskStatusResponse>, StatusCode> {
  let id = uuid::Uuid::parse_str(&task_id).map_err(|_| StatusCode::BAD_REQUEST)?;
  match state.resolve_task(id, scope).await {
    Some(status) => Ok(Json(status)),
    None => Err(StatusCode::NOT_FOUND),
  }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct CancelTaskResponse {
  pub success: bool,
  pub task_id: String,
  pub cancelled: bool,
  pub message: String,
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct ListTasksQuery {
  pub limit: Option<usize>,
  pub status: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ListTasksResponse {
  pub total: usize,
  pub tasks: Vec<TaskStatusResponse>,
}

#[utoipa::path(
  get,
  path = "/api/tasks",
  tag = "tasks",
  params(ListTasksQuery),
  responses((status = 200, description = "历史任务", body = ListTasksResponse))
)]
pub async fn list_tasks(
  Query(query): Query<ListTasksQuery>,
  State(state): State<Arc<AppState>>,
) -> Json<ListTasksResponse> {
  let limit = query.limit.unwrap_or(50).clamp(1, 500);
  let tasks = state.history.recent(limit, query.status.as_deref()).await;
  Json(ListTasksResponse {
    total: tasks.len(),
    tasks,
  })
}

#[derive(Debug, Serialize, ToSchema)]
pub struct QueueCounts {
  pub pending: usize,
  pub processing: usize,
  pub completed: usize,
  pub failed: usize,
  pub cancelled: usize,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct QueueResponse {
  pub counts: QueueCounts,
  pub active: Vec<TaskStatusResponse>,
}

#[utoipa::path(
  get,
  path = "/api/tasks/{task_id}/report.csv",
  tag = "tasks",
  params(("task_id" = String, Path, description = "Task UUID")),
  responses(
    (status = 200, description = "CSV 报告", content_type = "text/csv"),
    (status = 404, description = "任务不存在"),
  )
)]
pub async fn get_task_report_csv(
  Extension(scope): Extension<CallerScope>,
  Path(task_id): Path<String>,
  State(state): State<Arc<AppState>>,
) -> Result<impl IntoResponse, StatusCode> {
  let id = uuid::Uuid::parse_str(&task_id).map_err(|_| StatusCode::BAD_REQUEST)?;
  let task = state
    .resolve_task(id, scope)
    .await
    .ok_or(StatusCode::NOT_FOUND)?;

  let mut csv = String::from("file,status,output,size,duration_ms,error_code,error\n");
  if let Some(results) = task.results {
    for r in results {
      csv.push_str(&format!(
        "{},{},{},{},{},{},{}\n",
        csv_escape(&r.file),
        csv_escape(&r.status),
        csv_escape(r.published_output().unwrap_or("")),
        r.size.map(|v| v.to_string()).unwrap_or_default(),
        r.duration_ms.map(|v| v.to_string()).unwrap_or_default(),
        csv_escape(r.error_code.as_deref().unwrap_or("")),
        csv_escape(r.error.as_deref().unwrap_or("")),
      ));
    }
  }

  let filename = format!("task-{}-report.csv", &task_id[..8.min(task_id.len())]);
  Ok((
    [
      (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_string()),
      (
        header::CONTENT_DISPOSITION,
        format!("attachment; filename=\"{}\"", filename),
      ),
    ],
    csv,
  ))
}

fn csv_escape(s: &str) -> String {
  if s.contains(',') || s.contains('"') || s.contains('\n') {
    let escaped = s.replace('"', "\"\"");
    format!("\"{}\"", escaped)
  } else {
    s.to_string()
  }
}

#[utoipa::path(
  get,
  path = "/api/queue",
  tag = "tasks",
  responses((status = 200, description = "任务队列概览", body = QueueResponse))
)]
pub async fn get_queue(
  Extension(scope): Extension<CallerScope>,
  State(state): State<Arc<AppState>>,
) -> Json<QueueResponse> {
  let history_counts = state.history.status_counts(scope).await;
  let mut counts = QueueCounts {
    pending: 0,
    processing: 0,
    completed: history_counts.completed,
    failed: history_counts.failed,
    cancelled: history_counts.cancelled,
  };
  let mut active: Vec<TaskStatusResponse> = Vec::new();
  for entry in state.tasks.iter() {
    if !scope.permits(entry.source) {
      continue;
    }
    match entry.status {
      crate::state::TaskState::Pending => {
        counts.pending += 1;
        active.push(entry.to_response());
      }
      crate::state::TaskState::Processing => {
        counts.processing += 1;
        active.push(entry.to_response());
      }
      // 仅补充刚结束但尚未完成异步 SQLite 落盘的极短窗口条目，避免与 history_counts 重复累加。
      crate::state::TaskState::Completed if !entry.persisted => counts.completed += 1,
      crate::state::TaskState::Failed if !entry.persisted => counts.failed += 1,
      crate::state::TaskState::Cancelled if !entry.persisted => counts.cancelled += 1,
      _ => {}
    }
  }
  // 活跃任务按开始时间倒序，最多 50 条避免响应过大
  active.sort_by(|a, b| b.started_at.cmp(&a.started_at));
  active.truncate(50);
  Json(QueueResponse { counts, active })
}

#[utoipa::path(
  post,
  path = "/api/cancel/{task_id}",
  tag = "tasks",
  params(("task_id" = String, Path, description = "Task UUID")),
  responses(
    (status = 200, description = "取消请求受理", body = CancelTaskResponse),
    (status = 404, description = "任务不存在"),
  )
)]
pub async fn cancel_task(
  Extension(scope): Extension<CallerScope>,
  Path(task_id): Path<String>,
  State(state): State<Arc<AppState>>,
) -> Result<Json<CancelTaskResponse>, StatusCode> {
  let id = uuid::Uuid::parse_str(&task_id).map_err(|_| StatusCode::BAD_REQUEST)?;
  let switched = match state.request_cancel(id, scope) {
    Some(switched) => switched,
    None if state.history.get(id, scope).await.is_some() => false,
    None => return Err(StatusCode::NOT_FOUND),
  };
  Ok(Json(CancelTaskResponse {
    success: true,
    task_id,
    cancelled: switched,
    message: if switched {
      "已请求取消任务".to_string()
    } else {
      "任务已结束，仅记录取消标记".to_string()
    },
  }))
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::history::HistoryStore;
  use crate::state::{FileResult, TaskState};
  use uuid::Uuid;

  #[tokio::test]
  async fn status_csv_and_queue_fallback_to_sqlite_history() {
    let dir = std::env::temp_dir().join(format!("alexpdf-status-test-{}", Uuid::new_v4()));
    let store = Arc::new(HistoryStore::with_path(dir.join("history.sqlite")));
    let historic_id = Uuid::new_v4();
    store
      .append(&TaskStatusResponse {
        task_id: historic_id.to_string(),
        status: TaskState::Completed,
        progress: 100,
        current_file: None,
        total_files: 1,
        completed_files: 1,
        results: Some(vec![FileResult {
          file: "report.docx".to_string(),
          status: "success".to_string(),
          output: Some("/tmp/report.pdf".to_string()),
          size: Some(256),
          duration_ms: Some(15),
          error: None,
          error_code: None,
          executed_by: None,
        }]),
        error: None,
        error_code: None,
        started_at: "2026-01-01T00:00:00+08:00".to_string(),
      }, CallerScope::LocalControl)
      .await.unwrap();

    let state = Arc::new(AppState::with_history(store));
    let pending_id = state.create_task(1, CallerScope::LocalControl);

    let Json(found) = get_status(Extension(CallerScope::LocalControl), Path(historic_id.to_string()), State(state.clone()))
      .await
      .expect("historic status");
    assert_eq!(found.task_id, historic_id.to_string());

    let csv_resp = get_task_report_csv(Extension(CallerScope::LocalControl), Path(historic_id.to_string()), State(state.clone()))
      .await
      .expect("historic csv")
      .into_response();
    assert_eq!(csv_resp.status(), StatusCode::OK);

    let Json(queue) = get_queue(Extension(CallerScope::LocalControl), State(state.clone())).await;
    assert_eq!(queue.counts.pending, 1);
    assert_eq!(queue.counts.completed, 1);
    assert_eq!(queue.active.len(), 1);
    assert_eq!(queue.active[0].task_id, pending_id.to_string());

    let _ = std::fs::remove_dir_all(&dir);
  }
}
