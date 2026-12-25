//! Cross-process exclusive file lock for `~/.agy-memory/`.
//!
//! Mirrors `openai/codex` `codex-rs/memories/write/src/workspace_lock.rs`:
//! the lock file lives *outside* `memory_root` (`<memory_root>.lock`) so git
//! baseline resets never unlink or replace the locked inode.

use crate::error::CoreError;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

const RETRY_INTERVAL: Duration = Duration::from_millis(25);

/// Holds an exclusive OS advisory lock on the memory workspace until dropped.
pub struct MemoryWorkspaceLock {
    file: File,
}

impl Drop for MemoryWorkspaceLock {
    fn drop(&mut self) {
        // Explicitly unlock before closing so a concurrent `fork()`->`exec()` in another
        // thread cannot keep the open file description's `flock` alive past drop.
        let _ = self.file.unlock();
    }
}

impl MemoryWorkspaceLock {
    /// Compute the sibling lock file path outside `memory_root`.
    pub fn lock_path(memory_root: &Path) -> std::path::PathBuf {
        let base_name = memory_root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "agy-memory".to_string());
        let parent = memory_root
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        parent.join(format!("{base_name}.lock"))
    }

    /// Try to acquire the lock immediately without blocking.
    /// Returns [`CoreError::WorkspaceBusy`] if another process holds it.
    pub fn try_acquire(memory_root: &Path) -> Result<Self, CoreError> {
        let lock_path = Self::lock_path(memory_root);
        if let Some(parent) = lock_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent).map_err(|e| CoreError::io(parent, e))?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| CoreError::io(&lock_path, e))?;
        match file.try_lock() {
            Ok(()) => Ok(Self { file }),
            Err(TryLockError::WouldBlock) => Err(CoreError::WorkspaceBusy(format!(
                "lock {} is held by another consolidation or handbook mutation",
                lock_path.display()
            ))),
            Err(TryLockError::Error(err)) => Err(CoreError::io(&lock_path, err)),
        }
    }

    /// Retry `try_acquire` every 25 ms until `timeout` elapses.
    pub fn acquire_with_timeout(memory_root: &Path, timeout: Duration) -> Result<Self, CoreError> {
        let deadline = Instant::now() + timeout;
        loop {
            match Self::try_acquire(memory_root) {
                Ok(lock) => return Ok(lock),
                Err(CoreError::WorkspaceBusy(msg)) => {
                    if Instant::now() >= deadline {
                        return Err(CoreError::WorkspaceBusy(msg));
                    }
                    thread::sleep(RETRY_INTERVAL);
                }
                Err(other) => return Err(other),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn lock_path_sits_outside_memory_root() {
        let p = Path::new("/home/alice/.agy-memory");
        assert_eq!(
            MemoryWorkspaceLock::lock_path(p),
            Path::new("/home/alice/.agy-memory.lock")
        );
    }

    #[test]
    fn mutual_exclusion_and_release_on_drop() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join(".agy-memory");

        let lock1 = MemoryWorkspaceLock::try_acquire(&root).unwrap();
        let busy = MemoryWorkspaceLock::try_acquire(&root);
        assert!(matches!(busy, Err(CoreError::WorkspaceBusy(_))));

        let timeout_err =
            MemoryWorkspaceLock::acquire_with_timeout(&root, Duration::from_millis(60));
        assert!(matches!(timeout_err, Err(CoreError::WorkspaceBusy(_))));

        drop(lock1);
        let lock2 = MemoryWorkspaceLock::try_acquire(&root).unwrap();
        drop(lock2);
    }
}
