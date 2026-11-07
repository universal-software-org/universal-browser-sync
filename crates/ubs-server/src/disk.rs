//! Free space on the disk holding the database and the files in transit. A
//! serving process keeps some of it back: writes that add data are refused
//! with `507 server_full` while less than [`Disk::reserve`] would be left, so
//! the disk never fills up so far that SQLite's write-ahead log, the hourly
//! cleanup (which frees space) or a backup can't run. Quotas are per account
//! and may add up to more than the disk; this is what keeps them honest.

use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;
use ubs_store_proto::StoreError;

use crate::error::{ApiError, ApiResult};

/// How often a serving process reads the free space.
pub const REFRESH: Duration = Duration::from_secs(2);

/// `free` before it has been read, or when it can't be: an `Option` stored in an atomic. [`Disk::free`] turns it back into `None`, and
/// [`Disk::check`] treats `None` as "allow the write".
const UNKNOWN: u64 = u64::MAX;

pub struct Disk {
    dir: PathBuf,
    reserve: AtomicU64,
    free: AtomicU64,
}

impl Disk {
    /// The disk `dir` is on, keeping `reserve` bytes free, read once now.
    pub fn new(dir: impl Into<PathBuf>, reserve: u64) -> Arc<Self> {
        let disk = Arc::new(Disk {
            dir: dir.into(),
            reserve: AtomicU64::new(reserve),
            free: AtomicU64::new(UNKNOWN),
        });
        disk.refresh();
        disk
    }

    /// Reads the free space again every [`REFRESH`] until the last other handle is dropped.
    pub fn spawn_refresh(self: &Arc<Self>) {
        let disk: Weak<Disk> = Arc::downgrade(self);
        crate::periodic::spawn(Duration::ZERO, REFRESH, move || {
            let alive = disk.upgrade().map(|d| d.refresh()).is_some();
            async move {
                if alive {
                    ControlFlow::Continue(())
                } else {
                    ControlFlow::Break(())
                }
            }
        });
    }

    /// Reads the free space now. A disk that can't be read is not held back:
    /// a full one still fails its writes, as `server_full` too.
    pub fn refresh(&self) -> Option<u64> {
        match available_space(&self.dir) {
            Ok(free) => {
                self.free.store(free, Ordering::Relaxed);
                Some(free)
            }
            Err(e) => {
                if self.free.swap(UNKNOWN, Ordering::Relaxed) != UNKNOWN {
                    tracing::warn!(dir = %self.dir.display(), error = %e, "can't read the free disk space");
                }
                None
            }
        }
    }

    /// Bytes free when last read.
    pub fn free(&self) -> Option<u64> {
        Some(self.free.load(Ordering::Relaxed)).filter(|&n| n != UNKNOWN)
    }

    /// Bytes kept free (`UBS_MIN_FREE_MIB`).
    pub fn reserve(&self) -> u64 {
        self.reserve.load(Ordering::Relaxed)
    }

    /// Refuses a write adding about `bytes` that would leave less than the reserve free. Allows it when the free space is unknown
    /// (never read, or unreadable): refusing every write on a disk we can't measure would be worse than the risk it guards.
    pub fn check(&self, bytes: u64) -> ApiResult<()> {
        match self.free() {
            Some(free) if free < self.reserve().saturating_add(bytes) => {
                Err(ApiError::Store(StoreError::Full))
            }
            _ => Ok(()),
        }
    }

    /// Keeps `reserve` bytes free from now on, for tests: more than the disk has fills it.
    #[doc(hidden)]
    pub fn set_reserve(&self, reserve: u64) {
        self.reserve.store(reserve, Ordering::Relaxed);
    }
}

/// Bytes free to this process on the disk `path` is on.
pub fn available_space(path: &Path) -> std::io::Result<u64> {
    fs4::available_space(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_reserve_free() {
        // Read once here, and not again: nothing refreshes it.
        let disk = Disk::new(std::env::temp_dir(), 0);
        let free = disk.free().unwrap();
        disk.set_reserve(free - 100);
        assert!(disk.check(100).is_ok());
        assert!(matches!(
            disk.check(101),
            Err(ApiError::Store(StoreError::Full))
        ));
        disk.set_reserve(free + 1);
        assert!(matches!(
            disk.check(0),
            Err(ApiError::Store(StoreError::Full))
        ));
    }
}
