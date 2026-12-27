//! The chunk files of blobs in transit, `<root>/<blob id>/<n>`. Plain filesystem code: which blobs exist is the database's business,
//! so listing what is on disk (`idle_dirs`) leaves deciding what to remove to the caller.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use ubs_store_proto::StoreError;

use uuid::Uuid;

use crate::error::{ApiError, ApiResult};

#[derive(Clone)]
pub(super) struct BlobFiles {
    root: Arc<Path>,
}

impl BlobFiles {
    pub fn new(root: PathBuf) -> Self {
        BlobFiles { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn dir(&self, blob_id: Uuid) -> PathBuf {
        self.root.join(blob_id.simple().to_string())
    }

    /// Writes chunk `index` whole or not at all: a reader never sees half of it.
    /// Runs in a blocking task that completes even if the request is cancelled, so
    /// an aborted upload never leaves an orphaned `.part` file behind.
    pub async fn write(&self, blob_id: Uuid, index: u32, data: &[u8]) -> ApiResult<()> {
        let dir = self.dir(blob_id);
        let part = dir.join(format!("{index}.{}.part", Uuid::new_v4().simple()));
        let dest = dir.join(index.to_string());
        let data = data.to_vec();
        let res = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            use std::io::Write as _;
            create_private_dir(&dir)?;
            let result = (|| -> std::io::Result<()> {
                let mut f = crate::private_file::create_new(&part)?;
                f.write_all(&data)?;
                std::fs::rename(&part, &dest)
            })();
            if result.is_err() {
                let _ = std::fs::remove_file(&part);
            }
            result
        })
        .await
        .map_err(|e| anyhow::anyhow!("writing a file chunk: {e}"))?;
        res.map_err(|e| {
            match e.kind() {
                ErrorKind::StorageFull => return ApiError::Store(StoreError::Full),
                // The blob was deleted meanwhile, its directory with it: not worth trying again.
                ErrorKind::NotFound => return ApiError::Store(StoreError::NotFound),
                _ => {}
            }
            anyhow::Error::from(e)
                .context("writing a file chunk")
                .into()
        })
    }

    /// Chunk `index`, or `None` when it is gone with its blob or was never restored with a backup.
    pub async fn read(&self, blob_id: Uuid, index: u32) -> ApiResult<Option<Vec<u8>>> {
        match tokio::fs::read(self.dir(blob_id).join(index.to_string())).await {
            Ok(data) => Ok(Some(data)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(anyhow::Error::from(e)
                .context("reading a file chunk")
                .into()),
        }
    }

    /// Removes all of a blob's chunks; a blob with none is fine.
    pub async fn remove(&self, blob_id: Uuid) -> ApiResult<()> {
        remove_dir(&self.dir(blob_id)).await
    }

    /// The blobs that have a directory unchanged for `idle`. Whether any of them still exists is for the caller to say.
    pub async fn idle_dirs(&self, idle: Duration) -> ApiResult<Vec<Uuid>> {
        let mut entries = match tokio::fs::read_dir(&self.root).await {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(anyhow::Error::from(e).context("listing file chunks").into()),
        };
        let mut found = Vec::new();
        while let Some(entry) = entries.next_entry().await.map_err(anyhow::Error::from)? {
            let Some(id) = entry
                .file_name()
                .to_str()
                .and_then(|name| Uuid::try_parse(name).ok())
            else {
                continue;
            };
            let changed = entry.metadata().await.and_then(|m| m.modified());
            let idle_for = changed
                .ok()
                .and_then(|at| SystemTime::now().duration_since(at).ok())
                .unwrap_or_default();
            if idle_for >= idle {
                found.push(id);
            }
        }
        Ok(found)
    }
}

async fn remove_dir(dir: &Path) -> ApiResult<()> {
    match tokio::fs::remove_dir_all(dir).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(anyhow::Error::from(e)
            .context(format!("removing {}", dir.display()))
            .into()),
    }
}

/// Creates `dir` (and its parent root) with mode 0700 on Unix.
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        let mut b = std::fs::DirBuilder::new();
        b.recursive(true).mode(0o700);
        b.create(dir)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn aborted_writes_leave_no_part_files() {
        let root = std::env::temp_dir().join(format!("ubs-blob-abort-{}", Uuid::new_v4()));
        let files = BlobFiles::new(root.clone());
        let blob_id = Uuid::new_v4();
        let data = vec![7u8; 256 * 1024];

        for _ in 0..40 {
            let fut = files.write(blob_id, 0, &data);
            let _ = tokio::time::timeout(Duration::from_micros(50), fut).await;
        }
        // Let any spawned tasks finish.
        tokio::time::sleep(Duration::from_millis(100)).await;

        let dir = files.dir(blob_id);
        let mut parts = Vec::new();
        if let Ok(mut entries) = tokio::fs::read_dir(&dir).await {
            while let Some(entry) = entries.next_entry().await.unwrap() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.ends_with(".part") {
                    parts.push(name);
                }
            }
        }
        let _ = std::fs::remove_dir_all(&root);
        assert!(
            parts.is_empty(),
            "aborted writes leaked .part files: {parts:?}"
        );
    }
}
