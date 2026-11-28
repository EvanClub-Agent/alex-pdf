//! Parent-side supervision of a reusable, process-isolated COM apartment.
use std::io;
use std::path::{Path, PathBuf};
#[cfg(any(windows, test))]
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
#[cfg(any(windows, test))]
use tokio::io::AsyncBufReadExt;
use tokio::io::{AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout};

#[cfg(any(windows, test))]
use tokio::process::Command;

use super::process_kill::KillTracker;
use super::types::{ConversionError, ConversionResult, DocumentKind, Engine};

#[derive(Serialize, Deserialize)]
pub(super) struct WorkerRequest {
  pub engine: Engine,
  pub kind: DocumentKind,
  pub input: PathBuf,
  pub output: PathBuf,
}

#[derive(Serialize, Deserialize)]
pub(super) enum WorkerEvent {
  Window(isize),
  Finished(Result<ConversionResult, ConversionError>),
}

struct ChildSession {
  child: Child,
  input: Option<ChildStdin>,
  output: Lines<BufReader<ChildStdout>>,
  tracker: KillTracker,
}

impl ChildSession {
  #[cfg(any(windows, test))]
  fn spawn(mut command: Command) -> io::Result<Self> {
    let tracker = KillTracker::capture();
    let mut child = command
      .stdin(Stdio::piped())
      .stdout(Stdio::piped())
      .kill_on_drop(true)
      .spawn()?;
    let input = child.stdin.take();
    let output = BufReader::new(child.stdout.take().expect("piped stdout")).lines();
    Ok(Self {
      child,
      input,
      output,
      tracker,
    })
  }

  async fn exchange(&mut self, req: &WorkerRequest) -> Result<ConversionResult, ConversionError> {
    let mut line = serde_json::to_vec(req).map_err(io::Error::other)?;
    line.push(b'\n');
    let input = self
      .input
      .as_mut()
      .ok_or_else(|| io::Error::other("COM 工作进程已关闭"))?;
    input.write_all(&line).await?;
    input.flush().await?;
    while let Some(line) = self.output.next_line().await? {
      match serde_json::from_str(&line).map_err(io::Error::other)? {
        WorkerEvent::Finished(result) => return result,
        WorkerEvent::Window(_hwnd) => {
          #[cfg(windows)]
          self.tracker.track_window(windows::Win32::Foundation::HWND(_hwnd));
        }
      }
    }
    Err(ConversionError::ComUnavailable("COM 工作进程提前退出".into()))
  }

  async fn stop(&mut self) {
    let _ = self.child.start_kill();
    if self.tracker.terminate_owned_process().is_none() {
      tracing::warn!("未确认独立 COM 宿主，已停止 AlexPDF 工作进程");
    }
    match tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await {
      Ok(Ok(_)) => {}
      Ok(Err(err)) => tracing::warn!(%err, "等待 COM 工作进程结束失败"),
      Err(_) => tracing::warn!("工作进程退出确认超时"),
    }
  }
}

impl Drop for ChildSession {
  fn drop(&mut self) {
    if matches!(self.child.try_wait(), Ok(None)) {
      let _ = self.child.start_kill();
      self.tracker.terminate_owned_process();
    }
  }
}

pub struct BatchWorker {
  engine: Engine,
  kind: DocumentKind,
  timeout_secs: u64,
  session: Option<ChildSession>,
}

impl BatchWorker {
  pub fn new(engine: Engine, kind: DocumentKind, timeout_secs: u64) -> Self {
    Self {
      engine,
      kind,
      timeout_secs,
      session: None,
    }
  }

  pub async fn convert(
    &mut self,
    input: &Path,
    output: &Path,
    cancel: Option<&AtomicBool>,
  ) -> Result<ConversionResult, ConversionError> {
    if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
      return Err(ConversionError::Cancelled);
    }
    if self.session.is_none() {
      #[cfg(not(windows))]
      return Err(ConversionError::ComUnavailable(
        "Office/WPS COM 仅支持 Windows".into(),
      ));
      #[cfg(windows)]
      {
        let mut cmd = Command::new(std::env::current_exe()?);
        cmd.arg("--alexpdf-com-worker").creation_flags(0x08000000); // CREATE_NO_WINDOW
        self.session = Some(ChildSession::spawn(cmd)?);
      }
    }
    // An unresponsive external COM host can finish late. Give each attempt a private directory
    // so a late export cannot replace the next attempt or the document published to the user.
    let dir = tempfile::tempdir_in(
      output
        .parent()
        .ok_or_else(|| io::Error::other("输出文件缺少目录"))?,
    )?;
    let req = WorkerRequest {
      engine: self.engine,
      kind: self.kind,
      input: input.to_owned(),
      output: dir.path().join("export.pdf"),
    };
    let session = self.session.as_mut().expect("active COM session");
    let result = tokio::select! {
      result = session.exchange(&req) => result,
      _ = tokio::time::sleep(Duration::from_secs(self.timeout_secs)) => Err(ConversionError::Timeout(self.timeout_secs)),
      _ = cancelled(cancel) => Err(ConversionError::Cancelled),
    };
    match result {
      Ok(mut result) => {
        std::fs::rename(&req.output, output)?;
        result.output = output.to_owned();
        Ok(result)
      }
      Err(err) => {
        if matches!(
          err,
          ConversionError::Timeout(_)
            | ConversionError::Cancelled
            | ConversionError::ComUnavailable(_)
            | ConversionError::Io(_)
        ) {
          if let Some(mut session) = self.session.take() {
            session.stop().await;
          }
        }
        Err(err)
      }
    }
  }

  pub async fn close(&mut self) {
    if let Some(mut session) = self.session.take() {
      drop(session.input.take()); // EOF requests Quit on the COM apartment thread.
      if tokio::time::timeout(Duration::from_secs(self.timeout_secs), session.child.wait())
        .await
        .is_err()
      {
        tracing::warn!("COM Quit 超时，正在回收工作进程");
        session.stop().await;
      }
    }
  }
}

async fn cancelled(flag: Option<&AtomicBool>) {
  let Some(flag) = flag else {
    return std::future::pending().await;
  };
  while !flag.load(Ordering::SeqCst) {
    tokio::time::sleep(Duration::from_millis(100)).await;
  }
}

#[cfg(all(test, unix))]
mod tests {
  use super::*;
  fn stalled_worker() -> BatchWorker {
    let mut worker = BatchWorker::new(Engine::Auto, DocumentKind::Word, 0);
    let mut cmd = Command::new("sleep");
    cmd.arg("30");
    worker.session = Some(ChildSession::spawn(cmd).unwrap());
    worker
  }

  #[tokio::test]
  async fn timeout_reaps_worker_before_it_reports_a_window_or_result() {
    let mut worker = stalled_worker();
    let dir = tempfile::tempdir().unwrap();
    let pdf = dir.path().join("result.pdf");
    let res = worker.convert(&dir.path().join("input.docx"), &pdf, None).await;
    assert!(matches!(res, Err(ConversionError::Timeout(_))));
    assert!(worker.session.is_none());
    assert_eq!(dir.path().read_dir().unwrap().count(), 0);
  }

  #[tokio::test]
  async fn shutdown_has_a_deadline_when_quit_hangs() {
    let mut worker = stalled_worker();
    tokio::time::timeout(Duration::from_secs(2), worker.close())
      .await
      .expect("bounded Quit");
    assert!(worker.session.is_none());
  }
}
