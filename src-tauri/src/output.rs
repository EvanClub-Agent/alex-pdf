use std::{
  io,
  path::{Path, PathBuf},
};
use tempfile::{Builder, TempPath};

use crate::settings::CollisionStrategy;

/// Office and remote downloads write only to this task's private path. The final name is
/// claimed by the filesystem at publication, including across simultaneous AlexPDF processes.
pub(crate) struct PdfOutput {
  target: PathBuf,
  pub staging: TempPath,
  strategy: CollisionStrategy,
}

impl PdfOutput {
  pub fn prepare(target: &Path, strategy: CollisionStrategy) -> io::Result<Option<Self>> {
    if strategy == CollisionStrategy::Skip && target.try_exists()? {
      return Ok(None);
    }
    let parent = target
      .parent()
      .ok_or_else(|| io::Error::other("输出文件缺少目录"))?;
    let staging = Builder::new()
      .prefix(".alexpdf-")
      .suffix(".pdf")
      .tempfile_in(parent)?
      .into_temp_path();
    Ok(Some(Self {
      target: target.to_owned(),
      staging,
      strategy,
    }))
  }

  pub fn publish(self) -> io::Result<Option<PathBuf>> {
    let Self {
      target,
      mut staging,
      strategy,
    } = self;
    if strategy == CollisionStrategy::Overwrite {
      staging.persist(&target)?;
      return Ok(Some(target));
    }
    let stem = target
      .file_stem()
      .ok_or_else(|| io::Error::other("输出文件缺少名称"))?;
    let mut candidate = target.clone();
    for suffix in 1u64.. {
      match staging.persist_noclobber(&candidate) {
        Ok(()) => return Ok(Some(candidate)),
        Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => {
          if strategy == CollisionStrategy::Skip {
            return Ok(None);
          }
          staging = err.path;
          let mut name = stem.to_os_string();
          name.push(format!("_{}.pdf", suffix));
          candidate = target.with_file_name(name);
        }
        Err(err) => return Err(err.error),
      }
    }
    Err(io::Error::other("可用输出文件名已耗尽"))
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::sync::{Arc, Barrier};

  #[test]
  fn simultaneous_publications_preserve_both_documents() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("合同.pdf");
    let barrier = Arc::new(Barrier::new(2));
    let writers: Vec<_> = [b"first".as_slice(), b"second".as_slice()]
      .into_iter()
      .map(|bytes| {
        let plan = PdfOutput::prepare(&target, CollisionStrategy::AutoNumber)
          .unwrap()
          .unwrap();
        std::fs::write(&plan.staging, bytes).unwrap();
        let barrier = barrier.clone();
        std::thread::spawn(move || {
          barrier.wait();
          let path = plan.publish().unwrap().unwrap();
          assert_eq!(std::fs::read(&path).unwrap(), bytes);
          path
        })
      })
      .collect();
    let mut names: Vec<_> = writers.into_iter().map(|w| w.join().unwrap()).collect();
    names.sort();
    assert_eq!(names, [target, dir.path().join("合同_1.pdf")]);
  }

  #[test]
  fn skip_preserves_file_created_during_conversion_and_overwrite_replaces_it() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("output.pdf");
    let plan = PdfOutput::prepare(&target, CollisionStrategy::Skip)
      .unwrap()
      .unwrap();
    std::fs::write(&target, b"original").unwrap();
    assert!(plan.publish().unwrap().is_none());
    assert_eq!(std::fs::read(&target).unwrap(), b"original");
    let plan = PdfOutput::prepare(&target, CollisionStrategy::Overwrite)
      .unwrap()
      .unwrap();
    std::fs::write(&plan.staging, b"replacement").unwrap();
    assert_eq!(plan.publish().unwrap(), Some(target.clone()));
    assert_eq!(std::fs::read(target).unwrap(), b"replacement");
    assert_eq!(dir.path().read_dir().unwrap().count(), 1);
  }
}
