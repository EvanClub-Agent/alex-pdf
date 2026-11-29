//! 任务历史持久化（SQLite）。
//!
//! 表结构：
//! ```sql
//! CREATE TABLE tasks (
//!   task_id    TEXT PRIMARY KEY,
//!   status     TEXT NOT NULL,
//!   started_at TEXT NOT NULL,
//!   source     TEXT,           -- 旧版记录缺少来源，保留 NULL
//!   payload    TEXT NOT NULL    -- 完整序列化的 TaskStatusResponse JSON
//! );
//! ```
//!
//! 把整个响应作为 JSON blob 落库，schema 简单，且新字段加进 TaskStatusResponse
//! 后历史不会失效；status / started_at 单独抽出来用于过滤与排序。
//!
//! 启动时若发现旧版的 history.jsonl，做一次性导入并重命名为 history.jsonl.imported。

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusqlite::{params, Connection};
use tracing::warn;
use uuid::Uuid;

use crate::gateway::CallerScope;
use crate::state::TaskStatusResponse;

const SQLITE_FILE: &str = "history.sqlite";
const LEGACY_JSONL_FILE: &str = "history.jsonl";
const MAX_RETURN: usize = 500;
pub const MAX_HISTORY_ROWS: usize = 5_000;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct HistoryStatusCounts {
  pub completed: usize,
  pub failed: usize,
  pub cancelled: usize,
}

pub struct HistoryStore {
  conn: Option<Mutex<Connection>>,
  max_rows: usize,
}

impl HistoryStore {
  pub fn new() -> Self {
    let Some(path) = data_dir().map(|d| d.join(SQLITE_FILE)) else {
      return Self {
        conn: None,
        max_rows: MAX_HISTORY_ROWS,
      };
    };
    Self::open_internal(path, MAX_HISTORY_ROWS, true)
  }

  pub fn with_path(path: PathBuf) -> Self {
    Self::open_internal(path, MAX_HISTORY_ROWS, false)
  }

  pub fn with_path_and_cap(path: PathBuf, max_rows: usize) -> Self {
    Self::open_internal(path, max_rows.max(1), false)
  }

  fn open_internal(path: PathBuf, max_rows: usize, migrate_legacy: bool) -> Self {
    if let Some(parent) = path.parent() {
      let _ = std::fs::create_dir_all(parent);
    }
    let mut conn = match Connection::open(&path) {
      Ok(c) => c,
      Err(err) => {
        warn!("history open failed: {}", err);
        return Self {
          conn: None,
          max_rows,
        };
      }
    };
    if let Err(err) = init_schema(&mut conn) {
      warn!("history schema init failed: {}", err);
      return Self {
        conn: None,
        max_rows,
      };
    }

    if migrate_legacy {
      if let Some(parent) = path.parent() {
        let legacy = parent.join(LEGACY_JSONL_FILE);
        if legacy.is_file() {
          match import_jsonl(&conn, &legacy) {
            Ok(count) => {
              tracing::info!("history: 导入 {} 条遗留 jsonl 记录", count);
              let archived = parent.join(format!("{}.imported", LEGACY_JSONL_FILE));
              let _ = std::fs::rename(&legacy, archived);
            }
            Err(err) => warn!("legacy jsonl import failed: {}", err),
          }
        }
      }
    }

    Self {
      conn: Some(Mutex::new(conn)),
      max_rows,
    }
  }

  pub async fn append(&self, entry: &TaskStatusResponse, source: CallerScope) -> anyhow::Result<()> {
    let connection = self.conn.as_ref().ok_or_else(|| anyhow::anyhow!("历史数据库不可用"))?;
    let payload = serde_json::to_string(entry)?;
    let conn = connection.lock().unwrap();
    conn.execute(
      "INSERT OR REPLACE INTO tasks (task_id, status, started_at, payload, source)
       VALUES (?1, ?2, ?3, ?4, ?5)",
      params![entry.task_id, entry.status.as_str(), entry.started_at, payload, source.as_str()],
    )?;
    prune_excess_rows(&conn, self.max_rows);
    Ok(())
  }

  pub async fn get(&self, task_id: Uuid, caller: CallerScope) -> Option<TaskStatusResponse> {
    let Some(conn) = self.conn.as_ref() else {
      return None;
    };
    let id_str = task_id.to_string();
    let conn = conn.lock().unwrap();
    let payload: Option<String> = conn
      .query_row(
        "SELECT payload FROM tasks WHERE task_id = ?1 AND (?2 IS NULL OR source = ?2)",
        params![id_str, caller.history_source_filter()],
        |row| row.get(0),
      )
      .ok();
    payload.and_then(|raw| serde_json::from_str::<TaskStatusResponse>(&raw).ok())
  }

  pub async fn status_counts(&self, caller: CallerScope) -> HistoryStatusCounts {
    let Some(conn) = self.conn.as_ref() else {
      return HistoryStatusCounts::default();
    };
    let conn = conn.lock().unwrap();
    let mut counts = HistoryStatusCounts::default();
    let Ok(mut stmt) = conn.prepare("SELECT status, COUNT(*) FROM tasks WHERE (?1 IS NULL OR source = ?1) GROUP BY status") else {
      return counts;
    };
    let Ok(rows) = stmt.query_map([caller.history_source_filter()], |row| {
      Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    }) else {
      return counts;
    };
    for (status, count) in rows.flatten() {
      let n = count.max(0) as usize;
      match status.as_str() {
        "completed" => counts.completed = n,
        "failed" => counts.failed = n,
        "cancelled" => counts.cancelled = n,
        _ => {}
      }
    }
    counts
  }

  /// 检查规范化后的文件路径是否曾作为历史任务的转换产物登记过。
  pub async fn contains_output_file(&self, canonical: &Path) -> bool {
    let Some(conn) = self.conn.as_ref() else {
      return false;
    };
    let target_name = canonical.file_name();
    let payloads: Vec<String> = {
      let conn = conn.lock().unwrap();
      let Ok(mut stmt) = conn.prepare("SELECT payload FROM tasks ORDER BY started_at DESC") else {
        return false;
      };
      let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0)) else {
        return false;
      };
      rows.flatten().collect()
    };

    for raw in payloads {
      let Ok(task) = serde_json::from_str::<TaskStatusResponse>(&raw) else {
        continue;
      };
      let Some(results) = task.results else {
        continue;
      };
      for item in results {
        let Some(output) = item.published_output() else {
          continue;
        };
        let candidate = PathBuf::from(output);
        // 先在内存中比对文件名，避免对不相关的历史条目发起磁盘 canonicalize 系统调用。
        if target_name.is_some() && candidate.file_name() != target_name {
          continue;
        }
        if let Ok(canon) = candidate.canonicalize() {
          if strip_unc(canon) == canonical {
            return true;
          }
        }
      }
    }
    false
  }

  pub async fn recent(
    &self,
    limit: usize,
    status_filter: Option<&str>,
  ) -> Vec<TaskStatusResponse> {
    let Some(conn) = self.conn.as_ref() else {
      return Vec::new();
    };
    let cap = limit.min(MAX_RETURN) as i64;
    let conn = conn.lock().unwrap();

    let mut entries = Vec::new();
    let exec = (|| -> rusqlite::Result<()> {
      if let Some(filter) = status_filter {
        let mut stmt = conn.prepare(
          "SELECT payload FROM tasks WHERE status = ?1 ORDER BY started_at DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![filter, cap], |row| row.get::<_, String>(0))?;
        for payload in rows.flatten() {
          if let Ok(item) = serde_json::from_str::<TaskStatusResponse>(&payload) {
            entries.push(item);
          }
        }
      } else {
        let mut stmt = conn
          .prepare("SELECT payload FROM tasks ORDER BY started_at DESC LIMIT ?1")?;
        let rows = stmt.query_map(params![cap], |row| row.get::<_, String>(0))?;
        for payload in rows.flatten() {
          if let Ok(item) = serde_json::from_str::<TaskStatusResponse>(&payload) {
            entries.push(item);
          }
        }
      }
      Ok(())
    })();
    if let Err(err) = exec {
      warn!("history query failed: {}", err);
    }
    entries
  }
}

fn init_schema(conn: &mut Connection) -> rusqlite::Result<()> {
  let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
  tx.execute_batch(
    "CREATE TABLE IF NOT EXISTS tasks (
       task_id    TEXT PRIMARY KEY,
       status     TEXT NOT NULL,
       started_at TEXT NOT NULL,
       payload    TEXT NOT NULL,
       source     TEXT
     );
     CREATE INDEX IF NOT EXISTS idx_tasks_status ON tasks(status);
     CREATE INDEX IF NOT EXISTS idx_tasks_started_at ON tasks(started_at);",
  )?;
  let has_source: bool = tx.query_row(
    "SELECT EXISTS(SELECT 1 FROM pragma_table_info('tasks') WHERE name = 'source')",
    [], |row| row.get(0),
  )?;
  if !has_source {
    // 旧版 SQLite 和 JSONL 均没有可信来源。NULL 记录只对本机控制台可见。
    tx.execute("ALTER TABLE tasks ADD COLUMN source TEXT", [])?;
  }
  tx.commit()
}

fn import_jsonl(conn: &Connection, path: &std::path::Path) -> rusqlite::Result<usize> {
  let content = std::fs::read_to_string(path)
    .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?;
  let tx = conn.unchecked_transaction()?;
  let mut count = 0;
  for line in content.lines() {
    let trimmed = line.trim();
    if trimmed.is_empty() {
      continue;
    }
    let Ok(entry) = serde_json::from_str::<TaskStatusResponse>(trimmed) else {
      continue;
    };
    // 导入可重试。若 SQLite 已有该任务，保留其来源和较新的终态快照。
    count += tx.execute(
      "INSERT INTO tasks (task_id, status, started_at, payload)
       VALUES (?1, ?2, ?3, ?4) ON CONFLICT(task_id) DO NOTHING",
      params![
        entry.task_id,
        entry.status.as_str(),
        entry.started_at,
        trimmed
      ],
    )?;
  }
  tx.commit()?;
  Ok(count)
}

fn prune_excess_rows(conn: &Connection, max_rows: usize) {
  let count = conn
    .query_row("SELECT COUNT(*) FROM tasks", [], |row| row.get::<_, i64>(0))
    .unwrap_or(0) as usize;
  if count <= max_rows {
    return;
  }
  if let Err(err) = conn.execute(
    "DELETE FROM tasks WHERE task_id NOT IN (
       SELECT task_id FROM tasks ORDER BY started_at DESC, rowid DESC LIMIT ?1
     )",
    params![max_rows as i64],
  ) {
    warn!("history prune failed: {}", err);
  }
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

fn data_dir() -> Option<PathBuf> {
  if !cfg!(target_os = "windows") {
    if let Some(home) = std::env::var_os("HOME") {
      return Some(PathBuf::from(home).join(".pdf-converter"));
    }
  }
  let base = std::env::var_os("APPDATA").or_else(|| std::env::var_os("LOCALAPPDATA"))?;
  Some(PathBuf::from(base).join("com.wordtopdf.converter"))
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::state::{FileResult, TaskState};

  fn sample_entry(id: Uuid, status: TaskState, started_at: &str, output: Option<String>) -> TaskStatusResponse {
    TaskStatusResponse {
      task_id: id.to_string(),
      status,
      progress: 100,
      current_file: None,
      total_files: 1,
      completed_files: 1,
      results: output.map(|out| {
        vec![FileResult {
          file: "doc.docx".to_string(),
          status: "success".to_string(),
          output: Some(out),
          size: Some(128),
          duration_ms: Some(42),
          error: None,
          error_code: None,
          executed_by: None,
        }]
      }),
      error: None,
      error_code: None,
      started_at: started_at.to_string(),
    }
  }

  #[tokio::test]
  async fn migrating_unattributed_history_keeps_it_desktop_only_after_reopening() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(SQLITE_FILE);
    let old = sample_entry(Uuid::new_v4(), TaskState::Completed, "2026-01-01", None);
    let imported = sample_entry(Uuid::new_v4(), TaskState::Completed, "2026-01-02", None);
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("CREATE TABLE tasks (
      task_id TEXT PRIMARY KEY, status TEXT NOT NULL, started_at TEXT NOT NULL, payload TEXT NOT NULL
    )").unwrap();
    conn.execute("INSERT INTO tasks VALUES (?1, ?2, ?3, ?4)", params![
      old.task_id, old.status.as_str(), old.started_at, serde_json::to_string(&old).unwrap(),
    ]).unwrap();
    drop(conn);
    std::fs::write(dir.path().join(LEGACY_JSONL_FILE), serde_json::to_string(&imported).unwrap()).unwrap();

    let store = HistoryStore::open_internal(path.clone(), MAX_HISTORY_ROWS, true);
    let gateway_id = Uuid::new_v4();
    let gateway_task = sample_entry(gateway_id, TaskState::Completed, "2026-01-03", None);
    store.append(&gateway_task, CallerScope::LanGateway).await.unwrap();
    drop(store);

    // 即使旧文件再次出现同一 ID，也不能抹掉新版记录的归属。
    std::fs::write(dir.path().join(LEGACY_JSONL_FILE), serde_json::to_string(&gateway_task).unwrap()).unwrap();
    let reopened = HistoryStore::open_internal(path, MAX_HISTORY_ROWS, true);
    for legacy in [old, imported] {
      let id = Uuid::parse_str(&legacy.task_id).unwrap();
      assert!(reopened.get(id, CallerScope::LocalControl).await.is_some());
      assert!(reopened.get(id, CallerScope::LanGateway).await.is_none());
    }
    assert!(reopened.get(gateway_id, CallerScope::LanGateway).await.is_some());
    assert_eq!(reopened.status_counts(CallerScope::LanGateway).await.completed, 1);
    assert_eq!(reopened.status_counts(CallerScope::LocalControl).await.completed, 3);
  }

  #[tokio::test]
  async fn supports_primary_key_lookup_counts_output_check_and_cap_pruning() {
    let dir = std::env::temp_dir().join(format!("alexpdf-history-test-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let pdf_path = dir.join("custom-out.pdf");
    std::fs::write(&pdf_path, b"%PDF-1.4\n").unwrap();
    let canonical_pdf = strip_unc(pdf_path.canonicalize().unwrap());

    let db_path = dir.join("history.sqlite");
    let store = HistoryStore::with_path_and_cap(db_path, 3);

    let id1 = Uuid::new_v4();
    let id2 = Uuid::new_v4();
    let id3 = Uuid::new_v4();
    let id4 = Uuid::new_v4();

    store
      .append(&sample_entry(id1, TaskState::Completed, "2026-01-01T00:00:01+08:00", None), CallerScope::LocalControl)
      .await.unwrap();
    store
      .append(&sample_entry(id2, TaskState::Failed, "2026-01-01T00:00:02+08:00", None), CallerScope::LocalControl)
      .await.unwrap();
    store
      .append(&sample_entry(
        id3,
        TaskState::Completed,
        "2026-01-01T00:00:03+08:00",
        Some(pdf_path.display().to_string()),
      ), CallerScope::LocalControl)
      .await.unwrap();
    store
      .append(&sample_entry(id4, TaskState::Cancelled, "2026-01-01T00:00:04+08:00", None), CallerScope::LocalControl)
      .await.unwrap();

    // 超过容量上限 3 后，最早的 id1 应被自动裁剪，最新的 3 条保留。
    assert!(store.get(id1, CallerScope::LocalControl).await.is_none());
    assert!(store.get(id2, CallerScope::LocalControl).await.is_some());
    assert!(store.get(id3, CallerScope::LocalControl).await.is_some());
    assert!(store.get(id4, CallerScope::LocalControl).await.is_some());

    let counts = store.status_counts(CallerScope::LocalControl).await;
    assert_eq!(
      counts,
      HistoryStatusCounts {
        completed: 1,
        failed: 1,
        cancelled: 1,
      }
    );

    assert!(store.contains_output_file(&canonical_pdf).await);
    let _ = std::fs::remove_dir_all(&dir);
  }
}
