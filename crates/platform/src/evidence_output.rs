//! Publish the two files from one evidence export together in a fresh versioned folder.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::staging::{StagingName, write_atomically};

pub const PDF_NAME: &str = "证据册.pdf";
pub const LIST_NAME: &str = "证据清单.xlsx";
const PREFIX: &str = "证据组卷 V";

/// The staging directory and destination share a volume. Readers can only see complete pairs
/// under the published name. Existing versions (including empty directories) are never reused.
pub fn write_bundle(parent: &Path, pdf: &[u8], xlsx: &[u8]) -> io::Result<PathBuf> {
    let stage = tempfile::Builder::new().prefix(".pdfcraft-evidence-").tempdir_in(parent)?;
    write_atomically(&stage.path().join(PDF_NAME), pdf, StagingName::TagThenSuffix)?;
    write_atomically(&stage.path().join(LIST_NAME), xlsx, StagingName::TagThenSuffix)?;
    let mut last = 0_u64;
    for entry in fs::read_dir(parent)? {
        let name = entry?.file_name();
        if let Some(n) = name.to_str().and_then(|s| s.strip_prefix(PREFIX)).and_then(|s| s.parse().ok()) {
            last = last.max(n);
        }
    }
    loop {
        last = last.checked_add(1).ok_or_else(|| io::Error::other("证据组卷版本号已用尽"))?;
        let dest = parent.join(format!("{PREFIX}{last}"));
        match publish(stage.path(), &dest) {
            Ok(()) => return Ok(dest),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn publish(stage: &Path, dest: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    match renameat_with(CWD, stage, CWD, dest, RenameFlags::NOREPLACE) {
        // Some network volumes implement standard directory rename only.
        Err(rustix::io::Errno::NOTSUP | rustix::io::Errno::NOSYS) => publish_reserved(stage, dest),
        other => other.map_err(Into::into),
    }
}

#[cfg(windows)]
fn publish(stage: &Path, dest: &Path) -> io::Result<()> {
    // Windows does not replace a directory with another directory. A concurrent successful
    // export may report access denied instead of already exists.
    fs::rename(stage, dest).map_err(|e| if dest.symlink_metadata().is_ok() { io::ErrorKind::AlreadyExists.into() } else { e })
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn publish(stage: &Path, dest: &Path) -> io::Result<()> {
    publish_reserved(stage, dest)
}

#[cfg(not(windows))]
fn publish_reserved(stage: &Path, dest: &Path) -> io::Result<()> {
    // Reserve the name exclusively; POSIX rename then replaces our own empty directory.
    fs::create_dir(dest)?;
    fs::rename(stage, dest).inspect_err(|_| {
        let _ = fs::remove_dir(dest);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_and_concurrent_exports_keep_whole_pairs_and_skip_existing_names() {
        let parent = tempfile::tempdir().unwrap();
        fs::create_dir(parent.path().join("证据组卷 V3")).unwrap();
        std::thread::scope(|scope| {
            for n in 1..=4_u8 {
                let dir = parent.path();
                scope.spawn(move || {
                    let out = write_bundle(dir, &[n], &[n, n]).unwrap();
                    assert_eq!(fs::read(out.join(PDF_NAME)).unwrap(), [n]);
                    assert_eq!(fs::read(out.join(LIST_NAME)).unwrap(), [n, n]);
                });
            }
        });
        assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 5);
        assert_eq!(fs::read_dir(parent.path().join("证据组卷 V3")).unwrap().count(), 0);
        assert!(parent.path().join("证据组卷 V7").is_dir());
    }
}
