//! File transfer: chunked upload sizing and blob creation.

use serde::{Deserialize, Serialize};

//
// A file goes up in chunks of `FILE_CHUNK_LEN` plaintext bytes, each sealed on its own
// (`ubs_crypto::FileKey`), as `application/octet-stream`. The server knows each chunk's sealed
// length from the file's size, and refuses any other.

/// Plaintext bytes per chunk and how many chunks a file takes: owned by `ubs-crypto`, which does the sealing.
pub use ubs_crypto::{FILE_CHUNK_LEN, file_chunk_count};
/// What sealing adds to a chunk: version byte, 24-byte nonce, 16-byte tag.
pub const FILE_CHUNK_OVERHEAD: u64 = ubs_crypto::ENVELOPE_OVERHEAD as u64;

/// The sealed length of chunk `index` of a file of `size` bytes, or `None` past the end.
pub fn sealed_chunk_len(size: u64, index: u64) -> Option<u64> {
    let chunks = file_chunk_count(size);
    if index >= chunks {
        return None;
    }
    let plain = if index + 1 < chunks {
        FILE_CHUNK_LEN
    } else {
        size - index * FILE_CHUNK_LEN
    };
    Some(plain + FILE_CHUNK_OVERHEAD)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct BlobCreate {
    /// The file's plaintext size in bytes.
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct BlobCreated {
    pub id: String,
    /// How many chunks to upload, numbered from 0.
    pub chunks: u64,
}
