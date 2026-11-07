//! Files that hold logins, hashes or wrapped keys: created readable only by their owner from the start, so there is no window in which
//! another user could open them.

use std::fs::{File, OpenOptions};
use std::path::Path;

/// Creates `path`, failing if it exists, with mode 0600 on Unix.
pub fn create_new(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)
}
