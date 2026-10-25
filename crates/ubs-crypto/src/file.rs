//! Files sent to a device: a random key per file, and the file sealed in chunks.
//!
//! Each chunk is a version-1 [envelope](crate::aead) whose associated data names the blob,
//! the chunk's index and whether it is the last one. The server cannot reorder chunks, move
//! them between blobs, or cut a file short: the receiver opens chunk `n - 1` as the last, and
//! a chunk sealed as not-last fails there. Chunks are not padded; the server learns the file's
//! size anyway.
//!
//! The key travels inside the send command, which is sealed to the target device.

use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::{Error, KEY_LEN, Result, aead};

const CHUNK_AAD_LABEL: &str = "ubs/v1/file";
/// Plaintext bytes per chunk; every chunk but the last is exactly this long.
pub const FILE_CHUNK_LEN: usize = 1024 * 1024;

/// How many chunks a file of `size` bytes is sealed in. An empty file is one empty chunk.
pub fn file_chunk_count(size: u64) -> u64 {
    size.div_ceil(FILE_CHUNK_LEN as u64).max(1)
}

#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct FileKey([u8; KEY_LEN]);

impl FileKey {
    pub fn generate() -> Self {
        let mut key = [0u8; KEY_LEN];
        getrandom::fill(&mut key).expect("system random number generator");
        FileKey(key)
    }

    pub fn from_slice(bytes: &[u8]) -> Result<Self> {
        Ok(FileKey(bytes.try_into().map_err(|_| Error::MalformedKey)?))
    }

    pub fn as_bytes(&self) -> &[u8; KEY_LEN] {
        &self.0
    }

    pub fn seal_chunk(&self, blob_id: &str, index: u32, last: bool, plaintext: &[u8]) -> Vec<u8> {
        aead::seal(&self.0, &chunk_aad(blob_id, index, last), plaintext)
    }

    pub fn open_chunk(
        &self,
        blob_id: &str,
        index: u32,
        last: bool,
        envelope: &[u8],
    ) -> Result<Vec<u8>> {
        aead::open(&self.0, &chunk_aad(blob_id, index, last), envelope)
    }
}

impl std::fmt::Debug for FileKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FileKey(..)")
    }
}

fn chunk_aad(blob_id: &str, index: u32, last: bool) -> Vec<u8> {
    aead::aad(
        CHUNK_AAD_LABEL,
        &[blob_id.as_bytes(), &index.to_be_bytes(), &[u8::from(last)]],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_counts() {
        let n = FILE_CHUNK_LEN as u64;
        assert_eq!(file_chunk_count(0), 1);
        assert_eq!(file_chunk_count(1), 1);
        assert_eq!(file_chunk_count(n), 1);
        assert_eq!(file_chunk_count(n + 1), 2);
        assert_eq!(file_chunk_count(3 * n), 3);
    }
}
