use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::{
  extract::multipart::MultipartError,
  extract::Multipart,
  extract::Query,
  extract::State,
  http::{header, StatusCode},
  response::{IntoResponse, Response},
  Extension, Json,
};
use futures_util::StreamExt;
use reqwest::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tracing::{error, warn};
use utoipa::{IntoParams, ToSchema};

use crate::cluster::types::{LocalIngressJob, RoutedConversionOutput};
use crate::gateway::CallerScope;
use crate::output::PdfOutput;
use crate::http_server::MAX_FILE_SIZE;
use crate::settings::{self, CollisionStrategy};
use crate::state::{AppState, FileResult, TaskState};
use crate::wps_com;
use crate::wps_com::types::{BatchItem, ConversionError, DocumentKind, Engine};

#[derive(Debug, Deserialize, IntoParams)]
pub struct ConvertQuery {
  #[serde(default)]
  pub r#async: bool,
  pub response: Option<String>,
  /// 可选: 指定本次转换使用的引擎 (auto / wps / office)，省略则使用全局设置。
  pub engine: Option<Engine>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SingleConvertResponse {
  pub success: bool,
  pub task_id: Option<String>,
  pub input_file: String,
  pub output_file: Option<String>,
  pub file_size: Option<u64>,
  #[schema(value_type = Option<u64>)]
  pub duration_ms: Option<u128>,
  pub message: String,
  pub error: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub error_code: Option<String>,
  #[serde(default)]
  pub executed_by: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct BatchConvertResponse {
  pub success: bool,
  pub task_id: Option<String>,
  pub total: usize,
  pub succeeded: usize,
  pub failed: usize,
  #[schema(value_type = Option<u64>)]
  pub duration_ms: Option<u128>,
  /// 每个结果按原始提交顺序排列，包括失败与跳过的文件。
  pub results: Option<Vec<FileResult>>,
  pub message: String,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct ConvertFromUrlRequest {
  pub url: String,
  pub output_name: Option<String>,
  pub output_folder: Option<String>,
  /// 任务终态后回调的 URL；服务端会 POST 任务最新快照。
  pub webhook_url: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct ConvertBatchFromUrlsRequest {
  pub urls: Vec<String>,
  pub output_folder: Option<String>,
  pub webhook_url: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ErrorResponse {
  pub success: bool,
  pub message: String,
}

type ApiError = (StatusCode, Json<ErrorResponse>);
type HandlerResult<T> = Result<Json<T>, ApiError>;
type ServiceResult<T> = Result<T, ApiError>;
type BinaryHandlerResult = Result<Response, ApiError>;

struct UploadedFile {
  original_name: String,
  path: tempfile::TempPath,
}

#[utoipa::path(
  post,
  path = "/api/convert-from-url",
  tag = "convert",
  params(ConvertQuery),
  request_body = ConvertFromUrlRequest,
  responses(
    (status = 200, description = "转换完成或异步任务已受理", body = SingleConvertResponse),
    (status = 400, description = "参数错误", body = ErrorResponse),
    (status = 409, description = "同名 PDF 已存在，按设置跳过", body = SingleConvertResponse),
  )
)]
pub async fn convert_from_url(
  State(state): State<Arc<AppState>>,
  Query(query): Query<ConvertQuery>,
  Extension(scope): Extension<CallerScope>,
  Json(payload): Json<ConvertFromUrlRequest>,
) -> BinaryHandlerResult {
  let url = payload.url.trim().to_string();
  if url.is_empty() {
    return Err((
      StatusCode::BAD_REQUEST,
      Json(ErrorResponse {
        success: false,
        message: "文档下载链接不能为空".to_string(),
      }),
    ));
  }

  let uploaded = download_remote_file(&url).await?;
  convert_uploaded_single(
    state,
    query,
    scope,
    uploaded,
    payload.output_name,
    payload.output_folder,
    payload.webhook_url,
    ("下载并转换任务已开始", "下载并转换成功"),
  )
  .await
}

/// 上传单文件转换为 PDF。multipart/form-data 字段：file (必填) / output_name (可选) / output_folder (可选，绝对路径)
#[utoipa::path(
  post,
  path = "/api/convert",
  tag = "convert",
  params(ConvertQuery),
  responses(
    (status = 200, description = "转换完成或异步任务已受理", body = SingleConvertResponse),
    (status = 400, description = "参数错误", body = ErrorResponse),
    (status = 409, description = "同名 PDF 已存在，按设置跳过", body = SingleConvertResponse),
  )
)]
pub async fn convert_single(
  State(state): State<Arc<AppState>>,
  Query(query): Query<ConvertQuery>,
  Extension(scope): Extension<CallerScope>,
  mut multipart: Multipart,
) -> BinaryHandlerResult {
  let mut output_name: Option<String> = None;
  let mut output_folder: Option<String> = None;
  let mut files: Vec<UploadedFile> = Vec::new();

  while let Some(field) = multipart.next_field().await.map_err(map_multipart_err)? {
    let name = field.name().unwrap_or_default().to_string();
    match name.as_str() {
      "output_name" => {
        output_name = Some(field.text().await.map_err(map_multipart_err)?);
      }
      "output_folder" => {
        let text = field.text().await.map_err(map_multipart_err)?;
        if !text.trim().is_empty() {
          output_folder = Some(text);
        }
      }
      "file" => {
        let uploaded = store_uploaded_file(field).await?;
        files.push(uploaded);
      }
      _ => {}
    }
  }

  let uploaded = match files.pop() {
    Some(file) => file,
    None => {
      return Err((
        StatusCode::BAD_REQUEST,
        Json(ErrorResponse {
          success: false,
          message: "缺少上传文件".to_string(),
        }),
      ));
    }
  };

  convert_uploaded_single(
    state,
    query,
    scope,
    uploaded,
    output_name,
    output_folder,
    None,
    ("转换任务已开始", "转换成功"),
  )
  .await
}

#[utoipa::path(
  post,
  path = "/api/convert-batch-from-urls",
  tag = "convert",
  params(ConvertQuery),
  request_body = ConvertBatchFromUrlsRequest,
  responses(
    (status = 200, description = "批量转换结果", body = BatchConvertResponse),
    (status = 400, description = "参数错误", body = ErrorResponse),
  )
)]
pub async fn convert_batch_from_urls(
  State(state): State<Arc<AppState>>,
  Query(query): Query<ConvertQuery>,
  Extension(scope): Extension<CallerScope>,
  Json(payload): Json<ConvertBatchFromUrlsRequest>,
) -> HandlerResult<BatchConvertResponse> {
  let urls = payload
    .urls
    .into_iter()
    .map(|url| url.trim().to_string())
    .filter(|url| !url.is_empty())
    .collect::<Vec<_>>();

  if urls.is_empty() {
    return Err((
      StatusCode::BAD_REQUEST,
      Json(ErrorResponse {
        success: false,
        message: "没有可下载的文档链接".to_string(),
      }),
    ));
  }

  let total_files = urls.len();
  let task_id = state.create_task(total_files, scope);
  if let Some(webhook) = payload.webhook_url.as_ref() {
    state.update_task(task_id, |t| t.webhook_url = Some(webhook.clone()));
  }

  let effective_folder = if scope == CallerScope::LanGateway {
    let dir = task_output_dir(&state, task_id, scope, None)?;
    Some(dir.display().to_string())
  } else {
    payload.output_folder
  };

  if query.r#async {
    spawn_batch_from_urls_task(
      state.clone(),
      task_id,
      urls,
      effective_folder,
      query.engine,
      collision_strategy(scope),
    );

    return Ok(Json(BatchConvertResponse {
      success: true,
      task_id: Some(task_id.to_string()),
      total: total_files,
      succeeded: 0,
      failed: 0,
      duration_ms: None,
      results: None,
      message: "下载并批量转换任务已开始".to_string(),
    }));
  }

  let results =
    download_and_convert_many(&state, task_id, urls, effective_folder, query.engine, collision_strategy(scope)).await
      .inspect_err(|err| record_task_failure(&state, task_id, err))?;
  let (succeeded, failed) = summarize_results(&results);

  state.update_task(task_id, |task| {
    task.results = results.clone();
    task.finalize(failed);
  });
  state.record_history(task_id);

  Ok(Json(BatchConvertResponse {
    success: failed == 0,
    task_id: Some(task_id.to_string()),
    total: results.len(),
    succeeded,
    failed,
    duration_ms: None,
    results: Some(results),
    message: if failed == 0 {
      "下载并批量转换完成".to_string()
    } else {
      "部分链接转换失败".to_string()
    },
  }))
}

/// 批量上传文件转换。multipart/form-data 字段：files[] / output_folder
#[utoipa::path(
  post,
  path = "/api/convert-batch",
  tag = "convert",
  params(ConvertQuery),
  responses(
    (status = 200, description = "批量转换结果", body = BatchConvertResponse),
    (status = 400, description = "参数错误", body = ErrorResponse),
  )
)]
pub async fn convert_batch(
  State(state): State<Arc<AppState>>,
  Query(query): Query<ConvertQuery>,
  Extension(scope): Extension<CallerScope>,
  mut multipart: Multipart,
) -> HandlerResult<BatchConvertResponse> {
  let mut output_folder: Option<String> = None;
  let mut files: Vec<UploadedFile> = Vec::new();

  while let Some(field) = multipart.next_field().await.map_err(map_multipart_err)? {
    let name = field.name().unwrap_or_default().to_string();
    match name.as_str() {
      "output_folder" => {
        output_folder = Some(field.text().await.map_err(map_multipart_err)?);
      }
      "files" | "files[]" => {
        let uploaded = store_uploaded_file(field).await?;
        files.push(uploaded);
      }
      _ => {}
    }
  }

  if files.is_empty() {
    return Err((
      StatusCode::BAD_REQUEST,
      Json(ErrorResponse {
        success: false,
        message: "没有可转换的文件".to_string(),
      }),
    ));
  }

  let kind = detect_batch_kind(&files)?;
  ensure_cluster_or_local_capable(&state, kind, query.engine)?;
  let total_files = files.len();
  let task_id = state.create_task(total_files, scope);
  let output_dir = task_output_dir(&state, task_id, scope, output_folder)?;

  if query.r#async {
    spawn_batch_task(state.clone(), task_id, kind, query.engine, files, output_dir, collision_strategy(scope));

    return Ok(Json(BatchConvertResponse {
      success: true,
      task_id: Some(task_id.to_string()),
      total: total_files,
      succeeded: 0,
      failed: 0,
      duration_ms: None,
      results: None,
      message: "转换任务已开始".to_string(),
    }));
  }

  let results = convert_many(&state, task_id, kind, query.engine, files, output_dir, collision_strategy(scope)).await;
  let (succeeded, failed) = summarize_results(&results);

  state.update_task(task_id, |task| {
    task.results = results.clone();
    task.finalize(failed);
  });
  state.record_history(task_id);

  Ok(Json(BatchConvertResponse {
    success: failed == 0,
    task_id: Some(task_id.to_string()),
    total: results.len(),
    succeeded,
    failed,
    duration_ms: None,
    results: Some(results),
    message: if failed == 0 {
      "转换完成".to_string()
    } else {
      "部分文件转换失败".to_string()
    },
  }))
}

enum SingleResponseMode {
  Json,
  File,
  Async,
}

async fn convert_uploaded_single(
  state: Arc<AppState>,
  query: ConvertQuery,
  scope: CallerScope,
  file: UploadedFile,
  output_name: Option<String>,
  output_folder: Option<String>,
  webhook_url: Option<String>,
  messages: (&str, &str),
) -> BinaryHandlerResult {
  let precheck = || {
    let kind = document_kind_from_name(&file.original_name)?;
    ensure_cluster_or_local_capable(&state, kind, query.engine)?;
    let output_file_name = output_name
      .as_deref()
      .and_then(sanitize_file_name)
      .map(normalize_output_name)
      .unwrap_or_else(|| default_output_name(&file.original_name));
    let mode = single_response_mode(&query)?;
    Ok((kind, output_file_name, mode))
  };
  let (kind, output_file_name, mode) = precheck()?;
  let task_id = state.create_task(1, scope);
  let output_dir = task_output_dir(&state, task_id, scope, output_folder)?;
  let output_path = output_dir.join(output_file_name);
  let strategy = collision_strategy(scope);

  state.update_task(task_id, |task| task.webhook_url = webhook_url);
  let job = LocalIngressJob {
    kind,
    engine: query.engine,
    original_name: file.original_name,
    input_path: file.path.to_path_buf(),
    output_path,
    cancel: state.get_cancel_flag(task_id),
  };
  let response = submit_single_task(state.clone(), task_id, job, strategy, mode, messages, file.path).await;
  if scope == CallerScope::LanGateway && matches!(query.response.as_deref(), Some("file")) {
    let _ = tokio::fs::remove_dir_all(state.gateway.spool_root().join(task_id.to_string())).await;
  }
  response
}

async fn submit_single_task(
  state: Arc<AppState>,
  task_id: uuid::Uuid,
  job: LocalIngressJob,
  strategy: CollisionStrategy,
  mode: SingleResponseMode,
  (pending_message, success_message): (&str, &str),
  upload: tempfile::TempPath,
) -> BinaryHandlerResult {
  let input_name = job.original_name.clone();
  let conversion = async move {
    let _upload = upload;
    run_single_task(state, task_id, job, strategy).await
  };
  if matches!(mode, SingleResponseMode::Async) {
    tokio::spawn(conversion);
    return Ok(Json(SingleConvertResponse {
      success: true,
      task_id: Some(task_id.to_string()),
      input_file: input_name,
      output_file: None,
      file_size: None,
      duration_ms: None,
      message: pending_message.into(),
      error: None,
      error_code: None,
      executed_by: None,
    })
    .into_response());
  }

  let result = conversion.await?;
  let (status, message) = match result.status.as_str() {
    "success" if matches!(mode, SingleResponseMode::File) => return pdf_file_response(&result),
    "success" => (StatusCode::OK, success_message),
    "skipped" => (StatusCode::CONFLICT, SKIPPED_EXISTING_MESSAGE),
    _ => return Err((
      StatusCode::INTERNAL_SERVER_ERROR,
      Json(ErrorResponse { success: false, message: format!("意外的单文件转换状态: {}", result.status) }),
    )),
  };
  Ok((status, Json(SingleConvertResponse {
    success: result.is_success(),
    task_id: Some(task_id.to_string()),
    input_file: result.file,
    output_file: result.output,
    file_size: result.size,
    duration_ms: result.duration_ms,
    message: message.into(),
    error: result.error,
    error_code: result.error_code,
    executed_by: result.executed_by,
  })).into_response())
}

fn spawn_batch_task(
  state: Arc<AppState>,
  task_id: uuid::Uuid,
  kind: DocumentKind,
  engine: Option<Engine>,
  files: Vec<UploadedFile>,
  output_dir: PathBuf,
  strategy: CollisionStrategy,
) {
  tokio::spawn(async move {
    let results = convert_many(&state, task_id, kind, engine, files, output_dir, strategy).await;
    let (_succeeded, failed) = summarize_results(&results);
    state.update_task(task_id, |task| {
      task.results = results;
      task.finalize(failed);
    });
    state.record_history(task_id);
  });
}

fn spawn_batch_from_urls_task(
  state: Arc<AppState>,
  task_id: uuid::Uuid,
  urls: Vec<String>,
  output_folder: Option<String>,
  engine: Option<Engine>,
  strategy: CollisionStrategy,
) {
  tokio::spawn(async move {
    match download_and_convert_many(&state, task_id, urls, output_folder, engine, strategy).await {
      Ok(results) => {
        let (_succeeded, failed) = summarize_results(&results);
        state.update_task(task_id, |task| {
          task.results = results;
          task.finalize(failed);
        });
      }
      Err((_, Json(err))) => {
        state.update_task(task_id, |task| {
          task.finalize_failed(err.message, "unknown".to_string());
        });
      }
    }
    state.record_history(task_id);
  });
}

async fn download_and_convert_many(
  state: &Arc<AppState>,
  task_id: uuid::Uuid,
  urls: Vec<String>,
  output_folder: Option<String>,
  engine: Option<Engine>,
  strategy: CollisionStrategy,
) -> ServiceResult<Vec<FileResult>> {
  state.update_task(task_id, |task| {
    task.status = TaskState::Processing;
    task.current_file = Some("准备下载文件".to_string());
  });

  let mut files = Vec::with_capacity(urls.len());
  for url in urls {
    state.update_task(task_id, |task| {
      task.current_file = Some(format!("下载中: {}", url));
    });

    files.push(download_remote_file(&url).await?);
  }
  let kind = detect_batch_kind(&files)?;
  ensure_cluster_or_local_capable(state, kind, engine)?;
  let output_dir = output_dir_from_input(output_folder)?;

  Ok(convert_many(state, task_id, kind, engine, files, output_dir, strategy).await)
}

async fn convert_many(
  state: &Arc<AppState>,
  task_id: uuid::Uuid,
  kind: DocumentKind,
  engine: Option<Engine>,
  files: Vec<UploadedFile>,
  output_dir: PathBuf,
  strategy: CollisionStrategy,
) -> Vec<FileResult> {
  state.update_task(task_id, |task| {
    task.status = TaskState::Processing;
  });

  let mut items = Vec::new();
  let mut outputs = Vec::new();
  let mut results = Vec::new();
  for (index, file) in files.into_iter().enumerate() {
    let target = output_dir.join(default_output_name(&file.original_name));
    match PdfOutput::prepare(&target, strategy) {
      Ok(Some(output)) => {
        items.push(BatchItem {
          file_name: file.original_name,
          input: file.path.to_path_buf(),
          output: output.staging.to_path_buf(),
        });
        outputs.push((index, output, file.path));
      }
      Ok(None) => {
        results.push((index, skipped_file(file.original_name)));
      }
      Err(err) => {
        results.push((index, failed_file(file.original_name, err.into())));
      }
    }
  }
  let cancel = state.get_cancel_flag(task_id);
  let finished = results.len();
  let total = finished + items.len();
  let progress = |done: usize, _: usize, item: &BatchItem| {
    state.update_task(task_id, |t| {
      t.current_file = Some(item.file_name.clone());
      t.completed_files = finished + done;
      t.progress = progress_for(finished + done, total);
    });
  };
  let outcomes = if items.is_empty() {
    Vec::new()
  } else if items.len() == 1 {
    let item = &items[0];
    let res = state
      .cluster
      .dispatch_single(LocalIngressJob {
        kind,
        engine,
        original_name: item.file_name.clone(),
        input_path: item.input.clone(),
        output_path: item.output.clone(),
        cancel,
      })
      .await;
    vec![(item.clone(), res)]
  } else if let Some(outcomes) = state
    .cluster
    .dispatch_batch_parallel(kind, engine, &items, cancel.clone(), progress)
    .await
  {
    outcomes
  } else {
    let queue = state.cluster.metrics().enter_queue();
    let _permit = state.acquire_conversion_permit().await;
    let _running = queue.promote_to_in_flight();
    let engine = engine.unwrap_or_else(|| settings::read_desktop_settings().engine);
    let mut session =
      wps_com::worker::BatchWorker::new(engine, kind, settings::read_conversion_timeout_secs());
    let mut outcomes = Vec::with_capacity(items.len());
    for item in &items {
      let res = session
        .convert(&item.input, &item.output, cancel.as_deref())
        .await
        .map(|res| {
          state
            .cluster
            .metrics()
            .record_success(false, res.duration_ms as u64);
          RoutedConversionOutput {
            output_path: res.output,
            file_size: res.file_size,
            duration_ms: res.duration_ms,
            executed_by: "本机".into(),
          }
        });
      outcomes.push((item.clone(), res));
      progress(outcomes.len(), items.len(), item);
    }
    session.close().await;
    outcomes
  };
  for ((item, outcome), (index, output, _upload)) in outcomes.into_iter().zip(outputs) {
    let name = item.file_name;
    let result = finish_output(&name, output, outcome);
    results.push((index, result.unwrap_or_else(|err| failed_file(name, err))));
  }
  state.update_task(task_id, |t| {
    t.completed_files = results.len();
    t.progress = 100;
  });
  results.sort_unstable_by_key(|(index, _)| *index);
  results.into_iter().map(|(_, result)| result).collect()
}

fn failed_file(file: String, err: ConversionError) -> FileResult {
  FileResult {
    file,
    status: "failed".into(),
    output: None,
    size: None,
    duration_ms: None,
    error: Some(err.to_string()),
    error_code: Some(err.code().into()),
    executed_by: None,
  }
}

const SKIPPED_EXISTING_MESSAGE: &str = "输出文件已存在，按设置跳过";

fn skipped_file(file: String) -> FileResult {
  FileResult {
    file,
    status: "skipped".into(),
    output: None,
    size: None,
    duration_ms: None,
    error: Some(SKIPPED_EXISTING_MESSAGE.into()),
    error_code: Some("skipped_existing".into()),
    executed_by: None,
  }
}

fn finish_output(
  name: &str,
  output: PdfOutput,
  result: Result<RoutedConversionOutput, ConversionError>,
) -> Result<FileResult, ConversionError> {
  let result = result?;
  match output.publish()? {
    Some(path) => Ok(FileResult {
      file: name.into(),
      status: "success".into(),
      output: Some(path.display().to_string()),
      size: Some(result.file_size),
      duration_ms: Some(result.duration_ms),
      error: None,
      error_code: None,
      executed_by: Some(result.executed_by),
    }),
    None => Ok(skipped_file(name.into())),
  }
}

pub(crate) async fn dispatch_file(
  state: &AppState,
  mut job: LocalIngressJob,
  strategy: CollisionStrategy,
) -> Result<FileResult, ConversionError> {
  let name = job.original_name.clone();
  let Some(output) = PdfOutput::prepare(&job.output_path, strategy)? else {
    return Ok(skipped_file(name));
  };
  job.output_path = output.staging.to_path_buf();
  finish_output(&name, output, state.cluster.dispatch_single(job).await)
}

async fn run_single_task(
  state: Arc<AppState>,
  task_id: uuid::Uuid,
  job: LocalIngressJob,
  strategy: CollisionStrategy,
) -> ServiceResult<FileResult> {
  let file_name = job.original_name.clone();
  state.update_task(task_id, |task| {
    task.status = TaskState::Processing;
    task.current_file = Some(file_name.clone());
  });

  let result = dispatch_file(&state, job, strategy).await;
  let result = match result {
    Ok(file) => {
      state.update_task(task_id, |task| task.finalize_single(file.clone()));
      Ok(file)
    }
    Err(err) => {
      if matches!(err, ConversionError::Timeout(_)) {
        warn!("Conversion timed out: {}", err);
      } else {
        error!("Conversion failed: {}", err);
      }
      let message = format!("{} ({})", err, file_name);
      state.update_task(task_id, |task| task.finalize_failed(message.clone(), err.code().into()));
      Err((StatusCode::INTERNAL_SERVER_ERROR, Json(ErrorResponse { success: false, message })))
    }
  };
  state.record_history(task_id);
  result
}

fn summarize_results(results: &[FileResult]) -> (usize, usize) {
  let mut succeeded = 0;
  let mut failed = 0;
  for item in results {
    if item.is_success() {
      succeeded += 1;
    } else {
      failed += 1;
    }
  }
  (succeeded, failed)
}

fn progress_for(completed: usize, total: usize) -> u8 {
  if total == 0 {
    return 0;
  }
  ((completed as f32 / total as f32) * 100.0).round() as u8
}

fn ensure_cluster_or_local_capable(
  state: &AppState,
  kind: DocumentKind,
  override_engine: Option<Engine>,
) -> ServiceResult<()> {
  if state.cluster.has_any_capable_node(kind, override_engine) {
    return Ok(());
  }
  let engine = override_engine.unwrap_or_else(|| crate::settings::read_desktop_settings().engine);
  let err = ConversionError::ComUnavailable("Office/WPS COM 组件未注册且局域网无可用节点".to_string());
  Err((
    StatusCode::SERVICE_UNAVAILABLE,
    Json(ErrorResponse {
      success: false,
      message: engine_unavailable_message(engine, &err),
    }),
  ))
}

fn engine_unavailable_message(engine: Engine, err: &crate::wps_com::types::ConversionError) -> String {
  match engine {
    Engine::Wps => format!("WPS 引擎不可用: {} — 请安装 WPS 或在设置中切换到 Microsoft Office", err),
    Engine::Office => format!("Microsoft Office 引擎不可用: {} — 请安装 Word/Excel 或在设置中切换到 WPS", err),
    Engine::Auto => format!("未检测到 WPS 或 Microsoft Office: {}", err),
  }
}

fn sanitize_file_name(name: &str) -> Option<String> {
  let candidate = Path::new(name)
    .file_name()
    .and_then(|v| v.to_str())
    .map(|v| v.trim())?;
  if candidate.is_empty() {
    return None;
  }
  Some(candidate.to_string())
}

fn default_output_name(input_name: &str) -> String {
  let stem = Path::new(input_name)
    .file_stem()
    .and_then(|v| v.to_str())
    .unwrap_or("document");
  format!("{}.pdf", stem)
}

fn document_kind_from_name(name: &str) -> ServiceResult<DocumentKind> {
  let ext = Path::new(name)
    .extension()
    .and_then(|v| v.to_str())
    .unwrap_or("");
  DocumentKind::from_extension(ext).ok_or_else(|| {
    (
      StatusCode::BAD_REQUEST,
      Json(ErrorResponse {
        success: false,
        message: format!("不支持的文件类型: {}", name),
      }),
    )
  })
}

fn detect_batch_kind(files: &[UploadedFile]) -> ServiceResult<DocumentKind> {
  let mut kind: Option<DocumentKind> = None;
  for file in files {
    let next = document_kind_from_name(&file.original_name)?;
    match kind {
      None => kind = Some(next),
      Some(existing) if existing == next => {}
      Some(_) => {
        return Err((
          StatusCode::BAD_REQUEST,
          Json(ErrorResponse {
            success: false,
            message: "批量转换暂不支持混合 Word/Excel 类型".to_string(),
          }),
        ));
      }
    }
  }
  Ok(kind.unwrap_or(DocumentKind::Word))
}

fn normalize_output_name(name: String) -> String {
  let path = Path::new(&name);
  let ext = path.extension().and_then(|v| v.to_str()).unwrap_or("");
  if ext.eq_ignore_ascii_case("pdf") {
    return name;
  }
  let stem = path.file_stem().and_then(|v| v.to_str()).unwrap_or("output");
  format!("{}.pdf", stem)
}

fn output_dir_from_input(output_folder: Option<String>) -> ServiceResult<PathBuf> {
  let folder = output_folder.or_else(crate::settings::read_default_output_dir);
  if let Some(folder) = folder {
    return ensure_output_dir(folder);
  }
  let fallback = settings::fallback_output_dir();
  std::fs::create_dir_all(&fallback).map_err(map_io_err)?;
  Ok(fallback)
}

fn ensure_output_dir(folder: String) -> ServiceResult<PathBuf> {
  let folder = folder.trim();
  if folder.is_empty() {
    return Err((
      StatusCode::BAD_REQUEST,
      Json(ErrorResponse {
        success: false,
        message: "输出目录不能为空".to_string(),
      }),
    ));
  }

  let path = PathBuf::from(folder);
  if !path.is_absolute() {
    return Err((
      StatusCode::BAD_REQUEST,
      Json(ErrorResponse {
        success: false,
        message: "输出目录必须是绝对路径".to_string(),
      }),
    ));
  }

  std::fs::create_dir_all(&path).map_err(|err| {
    (
      StatusCode::INTERNAL_SERVER_ERROR,
      Json(ErrorResponse {
        success: false,
        message: err.to_string(),
      }),
    )
  })?;

  Ok(path)
}

async fn store_uploaded_file(
  mut field: axum::extract::multipart::Field<'_>,
) -> ServiceResult<UploadedFile> {
  let file_name = field.file_name().unwrap_or("upload.docx").to_string();
  let ext = Path::new(&file_name)
    .extension()
    .and_then(|v| v.to_str())
    .unwrap_or("")
    .to_ascii_lowercase();

  if DocumentKind::from_extension(&ext).is_none() {
    return Err((
      StatusCode::BAD_REQUEST,
      Json(ErrorResponse {
        success: false,
        message: format!("不支持的文件类型: {}", file_name),
      }),
    ));
  }

  let (mut file, temp_path) = create_upload(&file_name).await?;

  let mut size = 0usize;
  while let Some(chunk) = field.chunk().await.map_err(map_multipart_err)? {
    size += chunk.len();
    if size > MAX_FILE_SIZE {
      return Err((
        StatusCode::PAYLOAD_TOO_LARGE,
        Json(ErrorResponse {
          success: false,
          message: format!("文件过大: {}", file_name),
        }),
      ));
    }
    file.write_all(&chunk).await.map_err(map_io_err)?;
  }
  file.flush().await.map_err(map_io_err)?;

  Ok(UploadedFile {
    original_name: file_name,
    path: temp_path,
  })
}

async fn download_remote_file(url: &str) -> ServiceResult<UploadedFile> {
  let parsed_url = reqwest::Url::parse(url).map_err(|_| {
    (
      StatusCode::BAD_REQUEST,
      Json(ErrorResponse {
        success: false,
        message: "无效的下载链接".to_string(),
      }),
    )
  })?;

  if !matches!(parsed_url.scheme(), "http" | "https") {
    return Err((
      StatusCode::BAD_REQUEST,
      Json(ErrorResponse {
        success: false,
        message: "仅支持 http/https 下载链接".to_string(),
      }),
    ));
  }

  let response = reqwest::Client::new()
    .get(parsed_url)
    .send()
    .await
    .map_err(map_download_err)?;

  if !response.status().is_success() {
    return Err((
      StatusCode::BAD_GATEWAY,
      Json(ErrorResponse {
        success: false,
        message: format!("下载失败: {}", response.status()),
      }),
    ));
  }

  if response
    .content_length()
    .is_some_and(|content_length| content_length > MAX_FILE_SIZE as u64)
  {
    return Err((
      StatusCode::PAYLOAD_TOO_LARGE,
      Json(ErrorResponse {
        success: false,
        message: "远程文件过大".to_string(),
      }),
    ));
  }

  let file_name = resolve_remote_file_name(url, &response)?;
  let (mut file, temp_path) = create_upload(&file_name).await?;

  let mut size = 0usize;
  let mut stream = response.bytes_stream();
  while let Some(chunk) = stream.next().await {
    let chunk = chunk.map_err(map_download_err)?;
    size += chunk.len();
    if size > MAX_FILE_SIZE {
      return Err((
        StatusCode::PAYLOAD_TOO_LARGE,
        Json(ErrorResponse {
          success: false,
          message: format!("远程文件过大: {}", file_name),
        }),
      ));
    }
    file.write_all(&chunk).await.map_err(map_io_err)?;
  }
  file.flush().await.map_err(map_io_err)?;

  Ok(UploadedFile {
    original_name: file_name,
    path: temp_path,
  })
}

async fn create_upload(name: &str) -> ServiceResult<(tokio::fs::File, tempfile::TempPath)> {
  let dir = upload_temp_dir();
  tokio::fs::create_dir_all(&dir).await.map_err(map_io_err)?;
  // Office uses the extension to select its input format.
  let ext = Path::new(name).extension().and_then(|s| s.to_str()).unwrap_or("");
  let file = tempfile::Builder::new().suffix(&format!(".{ext}")).tempfile_in(dir).map_err(map_io_err)?;
  let (file, path) = file.into_parts();
  Ok((tokio::fs::File::from_std(file), path))
}

fn record_task_failure(state: &Arc<AppState>, id: uuid::Uuid, err: &ApiError) {
  state.update_task(id, |task| task.finalize_failed(err.1.message.clone(), "unknown".into()));
  state.record_history(id);
}

fn collision_strategy(scope: CallerScope) -> CollisionStrategy {
  match scope {
    CallerScope::LanGateway => CollisionStrategy::AutoNumber,
    CallerScope::LocalControl => settings::read_collision_strategy(),
  }
}

fn task_output_dir(state: &Arc<AppState>, id: uuid::Uuid, scope: CallerScope, folder: Option<String>) -> ServiceResult<PathBuf> {
  let dir = if scope == CallerScope::LanGateway {
    state.gateway.ensure_task_spool_dir(id).map_err(map_io_err)
  } else {
    output_dir_from_input(folder)
  };
  dir.inspect_err(|err| record_task_failure(state, id, err))
}

fn resolve_remote_file_name(url: &str, response: &reqwest::Response) -> ServiceResult<String> {
  let header_name = response
    .headers()
    .get(CONTENT_DISPOSITION)
    .and_then(|value| value.to_str().ok())
    .and_then(extract_filename_from_content_disposition);

  let url_name = reqwest::Url::parse(url)
    .ok()
    .and_then(|parsed| {
      parsed
        .path_segments()
        .and_then(|segments| segments.last().map(|segment| segment.to_string()))
    })
    .filter(|name| !name.trim().is_empty());

  let mut file_name = header_name
    .or(url_name)
    .and_then(|name| sanitize_file_name(&name))
    .unwrap_or_else(|| "download".to_string());

  let ext = Path::new(&file_name)
    .extension()
    .and_then(|value| value.to_str())
    .unwrap_or("")
    .to_ascii_lowercase();

  if DocumentKind::from_extension(&ext).is_none() {
    if let Some(inferred_ext) = response
      .headers()
      .get(CONTENT_TYPE)
      .and_then(|value| value.to_str().ok())
      .and_then(extension_from_content_type)
    {
      let stem = Path::new(&file_name)
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("download");
      file_name = format!("{}.{}", stem, inferred_ext);
    }
  }

  document_kind_from_name(&file_name)?;
  Ok(file_name)
}

fn extract_filename_from_content_disposition(value: &str) -> Option<String> {
  value.split(';').map(str::trim).find_map(|part| {
    if let Some(raw) = part.strip_prefix("filename*=") {
      let decoded = raw.split("''").last().unwrap_or(raw);
      return Some(decoded.trim_matches('"').to_string());
    }
    part
      .strip_prefix("filename=")
      .map(|raw| raw.trim_matches('"').to_string())
  })
}

fn extension_from_content_type(content_type: &str) -> Option<&'static str> {
  let mime = content_type
    .split(';')
    .next()
    .unwrap_or("")
    .trim()
    .to_ascii_lowercase();

  match mime.as_str() {
    "application/msword" => Some("doc"),
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => Some("docx"),
    "application/vnd.ms-excel" => Some("xls"),
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => Some("xlsx"),
    _ => None,
  }
}

fn upload_temp_dir() -> PathBuf {
  std::env::temp_dir().join("wps-pdf-upload")
}

fn single_response_mode(query: &ConvertQuery) -> ServiceResult<SingleResponseMode> {
  match query.response.as_deref() {
    None | Some("json") if query.r#async => Ok(SingleResponseMode::Async),
    None | Some("json") => Ok(SingleResponseMode::Json),
    Some("file") if query.r#async => Err((
      StatusCode::BAD_REQUEST,
      Json(ErrorResponse {
        success: false,
        message: "异步模式不支持直接返回 PDF 文件流".into(),
      }),
    )),
    Some("file") => Ok(SingleResponseMode::File),
    Some(other) => Err((
      StatusCode::BAD_REQUEST,
      Json(ErrorResponse {
        success: false,
        message: format!("不支持的 response 参数: {}", other),
      }),
    )),
  }
}

fn pdf_file_response(file_result: &FileResult) -> BinaryHandlerResult {
  let output = file_result.published_output().ok_or_else(|| {
    (
      StatusCode::INTERNAL_SERVER_ERROR,
      Json(ErrorResponse {
        success: false,
        message: "未找到转换后的 PDF 文件".to_string(),
      }),
    )
  })?;

  let output_path = PathBuf::from(output);
  let file_name = output_path
    .file_name()
    .and_then(|name| name.to_str())
    .unwrap_or("output.pdf")
    .to_string();

  let data = std::fs::read(&output_path).map_err(|err| {
    (
      StatusCode::INTERNAL_SERVER_ERROR,
      Json(ErrorResponse {
        success: false,
        message: format!("读取 PDF 文件失败: {}", err),
      }),
    )
  })?;

  Ok((
    [
      (header::CONTENT_TYPE, "application/pdf".to_string()),
      (
        header::CONTENT_DISPOSITION,
        format!("attachment; filename=\"{}\"", file_name),
      ),
    ],
    data,
  )
    .into_response())
}

fn map_multipart_err(err: MultipartError) -> ApiError {
  (
    StatusCode::BAD_REQUEST,
    Json(ErrorResponse {
      success: false,
      message: err.to_string(),
    }),
  )
}

fn map_io_err(err: std::io::Error) -> ApiError {
  (
    StatusCode::INTERNAL_SERVER_ERROR,
    Json(ErrorResponse {
      success: false,
      message: err.to_string(),
    }),
  )
}

fn map_download_err(err: reqwest::Error) -> ApiError {
  (
    StatusCode::BAD_GATEWAY,
    Json(ErrorResponse {
      success: false,
      message: err.to_string(),
    }),
  )
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::history::HistoryStore;

  #[tokio::test]
  async fn batch_keeps_submission_order_when_a_later_input_is_skipped() {
    let root = tempfile::tempdir().unwrap();
    let state = Arc::new(AppState::with_history(Arc::new(HistoryStore::with_path(root.path().join("history.sqlite")))));
    let id = state.create_task(2, CallerScope::LocalControl);
    state.request_cancel(id, CallerScope::LocalControl);
    std::fs::write(root.path().join("second.pdf"), b"existing").unwrap();
    let files = ["first.docx", "second.docx"].map(|name| UploadedFile {
      original_name: name.into(),
      path: tempfile::NamedTempFile::new_in(root.path()).unwrap().into_temp_path(),
    });
    let results = convert_many(&state, id, DocumentKind::Word, None, files.into(), root.path().into(), CollisionStrategy::Skip).await;
    assert_eq!(results[0].file, "first.docx");
    assert_eq!(results[0].error_code.as_deref(), Some("cancelled"));
    assert_eq!(results[1].file, "second.docx");
    assert_eq!(results[1].status, "skipped");
  }

  #[test]
  fn skip_at_publication_discards_staged_pdf_and_its_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("report.pdf");
    let output = PdfOutput::prepare(&target, CollisionStrategy::Skip).unwrap().unwrap();
    let staging = output.staging.to_path_buf();
    let generated = b"%PDF-1.7 new report";
    std::fs::write(&staging, generated).unwrap();
    std::fs::write(&target, b"winning report").unwrap();
    let converted = RoutedConversionOutput {
      output_path: staging.clone(),
      file_size: generated.len() as u64,
      duration_ms: 1,
      executed_by: "本机".into(),
    };
    let file = finish_output("report.docx", output, Ok(converted)).unwrap();
    assert_eq!(file.status, "skipped");
    assert_eq!(file.error_code.as_deref(), Some("skipped_existing"));
    assert!(file.output.is_none());
    assert!(file.size.is_none());
    assert!(file.executed_by.is_none());
    assert_eq!(std::fs::read(target).unwrap(), b"winning report");
    assert!(!staging.exists());
  }

  #[tokio::test]
  async fn single_skip_returns_conflict_for_json_and_pdf_and_records_async_failure() {
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(AppState::with_history(Arc::new(HistoryStore::with_path(
      dir.path().join("history.sqlite"),
    ))));
    let target = dir.path().join("report.pdf");
    let original = b"%PDF-1.7 existing report";
    std::fs::write(&target, original).unwrap();

    for (response, asynchronous) in [("json", false), ("file", false), ("json", true)] {
      let task_id = state.create_task(1, CallerScope::LocalControl);
      let input_path = dir.path().join("report.docx");
      std::fs::write(&input_path, b"new document").unwrap();
      let job = LocalIngressJob {
        kind: DocumentKind::Word,
        engine: None,
        original_name: "report.docx".into(),
        input_path: input_path.clone(),
        output_path: target.clone(),
        cancel: state.get_cancel_flag(task_id),
      };
      let mode = single_response_mode(&ConvertQuery {
        r#async: asynchronous,
        response: Some(response.into()),
        engine: None,
      }).unwrap();
      let reply = submit_single_task(
        state.clone(), task_id, job, CollisionStrategy::Skip, mode, ("已受理", "转换成功"),
        tempfile::TempPath::try_from_path(input_path.clone()).unwrap(),
      ).await.unwrap();
      let expected_status = if asynchronous { StatusCode::OK } else { StatusCode::CONFLICT };
      assert_eq!(reply.status(), expected_status);
      assert_eq!(reply.headers()[header::CONTENT_TYPE], "application/json");
      let bytes = axum::body::to_bytes(reply.into_body(), 4096).await.unwrap();
      let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
      assert_eq!(body["success"], asynchronous);
      assert_eq!(body["task_id"], task_id.to_string());
      assert_eq!(body["input_file"], "report.docx");
      assert!(body["output_file"].is_null());
      if !asynchronous {
        assert_eq!(body["error_code"], "skipped_existing");
        assert_eq!(body["message"], SKIPPED_EXISTING_MESSAGE);
        assert_eq!(body["error"], SKIPPED_EXISTING_MESSAGE);
      }

      // 等待终态快照落盘，同时覆盖异步任务以及重启后轮询的结果。
      let task = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
          if let Some(task) = state.history.get(task_id, CallerScope::LocalControl).await {
            break task;
          }
          tokio::task::yield_now().await;
        }
      }).await.unwrap();
      assert_eq!(task.status, TaskState::Failed);
      assert_eq!(task.error_code.as_deref(), Some("skipped_existing"));
      assert_eq!(task.completed_files, 1);
      let results = task.results.unwrap();
      assert_eq!(results.len(), 1);
      assert_eq!(results[0].status, "skipped");
      assert!(results[0].output.is_none());
      assert_eq!(summarize_results(&results), (0, 1));
      assert_eq!(std::fs::read(&target).unwrap(), original);
      assert!(!input_path.exists());
    }
  }
}
