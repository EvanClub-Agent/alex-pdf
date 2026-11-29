//! 监听文件夹自动转换。
//!
//! 周期 (默认 5s) 扫描 settings 中的 watch_folders；对每个支持的源文件做"稳定性判定"——
//! 连续两次扫描 mtime + size 完全一致才视为写入完成，避免边写边转。稳定后异步入队，
//! 统一复用全局 `Semaphore(1)`、单文件超时熔断与 `KillTracker` 子进程回收。
//!
//! 不引入 notify crate；轮询足以覆盖小型批处理场景，避免跨平台 inotify / kqueue 适配工作。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tracing::warn;

use crate::cluster::types::LocalIngressJob;
use crate::settings::{self, WatchFolder};
use crate::state::{AppState, FileResult, TaskState};
use crate::wps_com::types::DocumentKind;

const POLL_INTERVAL_SECS: u64 = 5;
const STABLE_AFTER_SECS: u64 = 5;

#[derive(Debug, Clone)]
struct Tracked {
  size: u64,
  mtime_unix_ms: i128,
  /// 第一次稳定的时刻；保证 size+mtime 至少持续 STABLE_AFTER_SECS 后才转。
  stable_since: Option<Instant>,
  processed: bool,
}

/// 更新单个候选文件的稳定性状态，返回本次扫描是否达到可触发转换条件。
fn advance_tracked_state(
  entry_state: &mut Tracked,
  size: u64,
  mtime_unix_ms: i128,
  now: Instant,
  stable_window: Duration,
) -> bool {
  if entry_state.size != size || entry_state.mtime_unix_ms != mtime_unix_ms {
    // 文件仍在被写入，或原文件已被新内容替换：重置稳定计时与已处理标记。
    entry_state.size = size;
    entry_state.mtime_unix_ms = mtime_unix_ms;
    entry_state.stable_since = None;
    entry_state.processed = false;
    return false;
  }
  if entry_state.processed {
    return false;
  }
  let stable_since = entry_state.stable_since.get_or_insert(now);
  if now.duration_since(*stable_since) < stable_window {
    return false;
  }
  entry_state.processed = true;
  true
}

pub async fn run(state: Arc<AppState>) {
  let mut tracked: HashMap<PathBuf, Tracked> = HashMap::new();
  let mut tick = tokio::time::interval(Duration::from_secs(POLL_INTERVAL_SECS));
  loop {
    tick.tick().await;
    // 清理已被移走或删除的路径，避免常驻泄漏并允许重新放入同名文件触发转换。
    tracked.retain(|path, _| path.exists());

    let folders = settings::read_desktop_settings().watch_folders;
    if folders.is_empty() {
      continue;
    }
    for folder in folders {
      if let Err(err) = scan_folder(&state, &folder, &mut tracked).await {
        warn!("watcher scan {} failed: {}", folder.src, err);
      }
    }
  }
}

async fn scan_folder(
  state: &Arc<AppState>,
  folder: &WatchFolder,
  tracked: &mut HashMap<PathBuf, Tracked>,
) -> std::io::Result<()> {
  let src = PathBuf::from(&folder.src);
  if !src.is_dir() {
    return Ok(());
  }
  let dst = PathBuf::from(&folder.dst);
  std::fs::create_dir_all(&dst)?;

  let stable_window = Duration::from_secs(STABLE_AFTER_SECS);
  for entry in std::fs::read_dir(&src)? {
    let entry = entry?;
    let path = entry.path();
    if !path.is_file() {
      continue;
    }
    let ext = path
      .extension()
      .and_then(|e| e.to_str())
      .unwrap_or("")
      .to_ascii_lowercase();
    if DocumentKind::from_extension(&ext).is_none() {
      continue;
    }
    let metadata = match entry.metadata() {
      Ok(m) => m,
      Err(_) => continue,
    };
    let size = metadata.len();
    let mtime_unix_ms = metadata
      .modified()
      .ok()
      .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
      .map(|d| d.as_millis() as i128)
      .unwrap_or(0);

    let now = Instant::now();
    let entry_state = tracked.entry(path.clone()).or_insert(Tracked {
      size,
      mtime_unix_ms,
      stable_since: None,
      processed: false,
    });

    if !advance_tracked_state(entry_state, size, mtime_unix_ms, now, stable_window) {
      continue;
    }

    let state = Arc::clone(state);
    let src_path = path.clone();
    let dst_dir = dst.clone();
    let delete_source = folder.delete_source;
    tokio::spawn(async move {
      run_conversion(state, src_path, dst_dir, delete_source).await;
    });
  }
  Ok(())
}

// Keep the source extension for Office. This directory stays recoverable after a process crash.
fn claim_source(src: &Path) -> std::io::Result<PathBuf> {
  let parent = src.parent().ok_or_else(|| std::io::Error::other("源文件缺少父目录"))?;
  let staging = tempfile::Builder::new().prefix(".alexpdf-watch-").tempdir_in(parent)?;
  let name = src.file_name().ok_or_else(|| std::io::Error::other("源文件缺少名称"))?;
  let input = staging.path().join(name);
  std::fs::rename(src, &input)?;
  let _ = staging.keep();
  Ok(input)
}

fn release_source(input: &Path, original: &Path, converted: bool) -> std::io::Result<()> {
  if converted {
    std::fs::remove_file(input)?;
  } else {
    let mut claimed = tempfile::TempPath::try_from_path(input)?;
    // Failed restoration must leave the user's only copy in the recovery directory.
    claimed.disable_cleanup(true);
    claimed.persist_noclobber(original).map_err(|err| err.error)?;
  }
  if let Some(dir) = input.parent() { let _ = std::fs::remove_dir(dir); }
  Ok(())
}

async fn run_conversion(
  state: Arc<AppState>,
  src: PathBuf,
  dst_dir: PathBuf,
  delete_source: bool,
) {
  let file_name = src
    .file_name()
    .and_then(|n| n.to_str())
    .unwrap_or("")
    .to_string();
  let kind = match src
    .extension()
    .and_then(|e| e.to_str())
    .and_then(DocumentKind::from_extension)
  {
    Some(k) => k,
    None => return,
  };

  // 先登记为 Pending，直接交由 ClusterRouter 智能决策本机执行或溢出至局域网空闲节点。
  let task_id = state.create_task(1, crate::gateway::CallerScope::LocalControl);
  state.update_task(task_id, |t| {
    t.current_file = Some(file_name.clone());
  });

  let cancel_flag = state.get_cancel_flag(task_id);
  if cancel_flag
    .as_ref()
    .is_some_and(|flag| flag.load(Ordering::SeqCst))
  {
    state.update_task(task_id, |t| t.finalize(1));
    state.record_history(task_id);
    return;
  }

  let stem = src
    .file_stem()
    .and_then(|s| s.to_str())
    .unwrap_or("output");
  let target_path = dst_dir.join(format!("{}.pdf", stem));
  state.update_task(task_id, |t| {
    t.status = TaskState::Processing;
  });

  let input = if delete_source {
    match claim_source(&src) {
      Ok(path) => path,
      Err(err) => {
        state.update_task(task_id, |t| t.finalize_failed(format!("无法取得监控源文件：{err}"), "io_error".into()));
        state.record_history(task_id);
        return;
      }
    }
  } else {
    src.clone()
  };
  let job = LocalIngressJob {
    kind,
    engine: None,
    original_name: file_name.clone(),
    input_path: input.clone(),
    output_path: target_path,
    cancel: cancel_flag,
  };
  let result = crate::handlers::convert::dispatch_file(&state, job, settings::read_collision_strategy()).await;

  let converted = result.as_ref().is_ok_and(FileResult::is_success);
  let cleanup_error = if delete_source { release_source(&input, &src, converted).err() } else { None };
  match result {
    Ok(result) => {
      state.update_task(task_id, |task| task.finalize_single(result));
    }
    Err(err) => {
      state.update_task(task_id, |t| {
        t.results = vec![FileResult {
          file: file_name,
          status: "failed".to_string(),
          output: None,
          size: None,
          duration_ms: None,
          error: Some(err.to_string()),
          error_code: Some(err.code().to_string()),
          executed_by: None,
        }];
        t.finalize_failed(err.to_string(), err.code().to_string());
      });
    }
  }
  if let Some(err) = cleanup_error {
    state.update_task(task_id, |t| {
      let message = format!("源文件仍保存在 {}，请手动取回（{}）", input.display(), err);
      let message = t.error.take().map_or_else(|| message.clone(), |prior| format!("{prior}。{message}"));
      t.finalize_failed(message, "io_error".into());
    });
  }
  state.record_history(task_id);
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn finishing_a_claimed_source_preserves_new_arrivals() {
    for converted in [true, false] {
      let dir = tempfile::tempdir().unwrap();
      let original = dir.path().join("report.docx");
      std::fs::write(&original, b"first").unwrap();
      let input = claim_source(&original).unwrap();
      std::fs::write(&original, b"second").unwrap();
      let release = release_source(&input, &original, converted);
      assert_eq!(std::fs::read(&original).unwrap(), b"second");
      if converted {
        release.unwrap();
        assert!(!input.exists());
      } else {
        assert!(release.is_err());
        assert_eq!(std::fs::read(&input).unwrap(), b"first");
      }
    }
  }

  #[test]
  fn resets_processed_flag_when_file_size_or_mtime_changes() {
    let t0 = Instant::now();
    let window = Duration::from_secs(5);
    let mut tracked = Tracked {
      size: 100,
      mtime_unix_ms: 1_000,
      stable_since: None,
      processed: false,
    };

    // 首次发现只记录起点，不立即转换
    assert!(!advance_tracked_state(&mut tracked, 100, 1_000, t0, window));
    // 满 5 秒后触发一次转换
    assert!(advance_tracked_state(
      &mut tracked,
      100,
      1_000,
      t0 + Duration::from_secs(5),
      window
    ));
    assert!(tracked.processed);
    // 文件未变更时不会重复触发
    assert!(!advance_tracked_state(
      &mut tracked,
      100,
      1_000,
      t0 + Duration::from_secs(10),
      window
    ));

    // 原地覆盖新版本（mtime 或 size 变化）：重置 processed 并重新等待稳定窗口
    let t_mod = t0 + Duration::from_secs(15);
    assert!(!advance_tracked_state(&mut tracked, 240, 2_000, t_mod, window));
    assert!(!tracked.processed);
    assert!(!advance_tracked_state(&mut tracked, 240, 2_000, t_mod, window));
    assert!(advance_tracked_state(
      &mut tracked,
      240,
      2_000,
      t_mod + Duration::from_secs(5),
      window
    ));
  }
}
