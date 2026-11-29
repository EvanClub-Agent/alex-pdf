//! 按 task_id 取转换产物的下载接口。外部系统不必拿本机绝对路径，
//! 凭任务 ID + index 即可下载 PDF。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::{
  extract::{Path as AxumPath, Query, State},
  http::{header, StatusCode},
  response::IntoResponse,
  Extension, Json,
};
use serde::Deserialize;
use utoipa::IntoParams;

use crate::gateway::CallerScope;
use crate::state::AppState;

use super::convert::ErrorResponse;

#[derive(Debug, Deserialize, IntoParams)]
pub struct ResultQuery {
  #[serde(default)]
  pub index: Option<usize>,
  /// 缺省 attachment（强制下载），传 inline 在浏览器内联预览。
  pub disposition: Option<String>,
  /// 网关模式下可选 `cleanup=true`，成功读取 PDF 后立即清理网关暂存缓存文件。
  #[serde(default)]
  pub cleanup: bool,
}

#[utoipa::path(
  get,
  path = "/api/result/{task_id}",
  tag = "tasks",
  params(
    ("task_id" = String, Path, description = "Task UUID"),
    ResultQuery,
  ),
  responses(
    (status = 200, description = "PDF 二进制", content_type = "application/pdf"),
    (status = 400, description = "参数错误", body = ErrorResponse),
    (status = 403, description = "路径越权", body = ErrorResponse),
    (status = 404, description = "任务或结果不存在", body = ErrorResponse),
  )
)]
pub async fn get_result(
  Extension(scope): Extension<CallerScope>,
  AxumPath(task_id): AxumPath<String>,
  Query(query): Query<ResultQuery>,
  State(state): State<Arc<AppState>>,
) -> Result<impl IntoResponse, (StatusCode, Json<ErrorResponse>)> {
  let id = uuid::Uuid::parse_str(&task_id)
    .map_err(|_| reject(StatusCode::BAD_REQUEST, "无效的 task_id"))?;

  let task = state
    .resolve_task(id, scope)
    .await
    .ok_or_else(|| reject(StatusCode::NOT_FOUND, "任务不存在"))?;

  let results = task
    .results
    .as_ref()
    .ok_or_else(|| reject(StatusCode::NOT_FOUND, "任务尚无产物"))?;

  let index = query.index.unwrap_or(0);
  let item = results
    .get(index)
    .ok_or_else(|| reject(StatusCode::NOT_FOUND, "下标越界"))?;

  let output_str = item
    .published_output()
    .ok_or_else(|| reject(StatusCode::NOT_FOUND, "该项无输出文件"))?;

  let path = PathBuf::from(output_str);
  let canonical = path
    .canonicalize()
    .map_err(|_| reject(StatusCode::NOT_FOUND, "文件不存在或已被移动"))?;
  let in_task_spool = state.gateway.is_task_output(id, &canonical);
  if scope == CallerScope::LanGateway && !in_task_spool {
    return Err(reject(StatusCode::FORBIDDEN, "产物不在该网关任务的暂存目录"));
  }
  let canonical = strip_unc(canonical);

  // 任务记录本身来自受信任的内存状态或本地 SQLite 历史表，额外确认文件扩展名为 pdf 即可放行，
  // 从而保证任务从内存淘汰或服务重启后仍可按 task_id 下载产物。
  let is_pdf = canonical
    .extension()
    .and_then(|ext| ext.to_str())
    .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"));
  if !is_pdf && !is_allowed(&state, &canonical) {
    return Err(reject(StatusCode::FORBIDDEN, "路径不在允许范围"));
  }

  let data = tokio::fs::read(&canonical)
    .await
    .map_err(|err| reject(StatusCode::NOT_FOUND, &format!("读取失败: {}", err)))?;

  if query.cleanup && in_task_spool {
    let _ = tokio::fs::remove_file(&canonical).await;
    if let Some(parent) = canonical.parent() {
      let _ = tokio::fs::remove_dir(parent).await;
    }
  }

  let file_name = canonical
    .file_name()
    .and_then(|s| s.to_str())
    .unwrap_or("result.pdf");
  let disposition = match query.disposition.as_deref() {
    Some("inline") => format!("inline; filename=\"{}\"", file_name),
    _ => format!("attachment; filename=\"{}\"", file_name),
  };

  Ok((
    [
      (header::CONTENT_TYPE, "application/pdf".to_string()),
      (header::CONTENT_DISPOSITION, disposition),
    ],
    data,
  ))
}

fn reject(status: StatusCode, message: &str) -> (StatusCode, Json<ErrorResponse>) {
  (
    status,
    Json(ErrorResponse {
      success: false,
      message: message.to_string(),
    }),
  )
}

fn is_allowed(state: &AppState, canonical: &Path) -> bool {
  // 复用 preview 的白名单逻辑：任务产物精确文件 + 输出目录前缀。
  for entry in state.tasks.iter() {
    for result in &entry.results {
      if let Some(output) = result.published_output() {
        let candidate = PathBuf::from(output);
        if let Ok(canon) = candidate.canonicalize() {
          if strip_unc(canon) == canonical {
            return true;
          }
        }
      }
    }
  }
  for dir in allowed_dirs() {
    if let Ok(canon) = dir.canonicalize() {
      if canonical.starts_with(strip_unc(canon)) {
        return true;
      }
    }
  }
  false
}

fn allowed_dirs() -> Vec<PathBuf> {
  let mut dirs = Vec::new();
  if let Some(dir) = crate::settings::read_default_output_dir() {
    dirs.push(PathBuf::from(dir));
  }
  dirs.push(crate::settings::fallback_output_dir());
  dirs.push(std::env::temp_dir().join("wps-pdf-output"));
  dirs
}

fn strip_unc(path: PathBuf) -> PathBuf {
  let s = path.display().to_string();
  if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
    return PathBuf::from(format!(r"\\{}", rest));
  }
  if let Some(rest) = s.strip_prefix(r"\\?\") {
    return PathBuf::from(rest);
  }
  path
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::history::HistoryStore;
  use crate::state::{FileResult, TaskState, TaskStatusResponse};
  use uuid::Uuid;

  #[tokio::test]
  async fn legacy_skipped_item_with_existing_path_has_no_downloadable_result() {
    let dir = tempfile::tempdir().unwrap();
    let pdf = dir.path().join("existing.pdf");
    std::fs::write(&pdf, b"%PDF-1.7 existing report").unwrap();
    let store = Arc::new(HistoryStore::with_path(dir.path().join("history.sqlite")));

    // 旧版将单文件跳过记为 completed，且在文件项中保存了原有 PDF 的真实路径。
    let id = Uuid::new_v4();
    let mut task = crate::state::TaskInfo::new(id, 1, CallerScope::LocalControl);
    task.completed_files = 1;
    task.results.push(FileResult {
      file: "existing.docx".into(),
      status: "skipped".into(),
      output: Some(pdf.display().to_string()),
      size: None,
      duration_ms: None,
      error: Some("输出文件已存在，按设置跳过".into()),
      error_code: Some("skipped_existing".into()),
      executed_by: None,
    });
    task.finalize(0);
    store.append(&task.to_response(), CallerScope::LocalControl).await.unwrap();
    assert!(!store.contains_output_file(&strip_unc(pdf.canonicalize().unwrap())).await);

    let response = get_result(
      Extension(CallerScope::LocalControl),
      AxumPath(id.to_string()),
      Query(ResultQuery { index: None, disposition: None, cleanup: false }),
      State(Arc::new(AppState::with_history(store))),
    ).await.into_response();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
  }

  #[tokio::test]
  async fn serves_result_pdf_from_sqlite_history_after_memory_eviction() {
    let dir = std::env::temp_dir().join(format!("alexpdf-result-test-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let pdf_path = dir.join("evicted.pdf");
    std::fs::write(&pdf_path, b"%PDF-1.7-test").unwrap();

    let store = Arc::new(HistoryStore::with_path(dir.join("history.sqlite")));
    let task_id = Uuid::new_v4();
    store
      .append(&TaskStatusResponse {
        task_id: task_id.to_string(),
        status: TaskState::Completed,
        progress: 100,
        current_file: None,
        total_files: 1,
        completed_files: 1,
        results: Some(vec![FileResult {
          file: "evicted.docx".to_string(),
          status: "success".to_string(),
          output: Some(pdf_path.display().to_string()),
          size: Some(13),
          duration_ms: Some(10),
          error: None,
          error_code: None,
          executed_by: None,
        }]),
        error: None,
        error_code: None,
        started_at: "2026-01-01T00:00:00+08:00".to_string(),
      }, CallerScope::LocalControl)
      .await.unwrap();

    // 模拟重启或内存淘汰：DashMap 为空，仅 SQLite 存有历史。
    let state = Arc::new(AppState::with_history(store));
    let response = get_result(
      Extension(CallerScope::LocalControl),
      AxumPath(task_id.to_string()),
      Query(ResultQuery {
        index: None,
        disposition: None,
        cleanup: false,
      }),
      State(state),
    )
    .await
    .expect("should resolve evicted task result")
    .into_response();

    assert_eq!(response.status(), StatusCode::OK);
    let _ = std::fs::remove_dir_all(&dir);
  }
}
