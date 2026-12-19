//! Local evidence for reusing a digest. Never part of the portable request.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

/// Linux can assign the same coarse timestamp to multiple writes, even
/// when the nanosecond field is nonzero. Sample before reading metadata
/// so we never remember a digest from a tick that is still in progress.
fn coarse_time() -> Option<Duration> {
    let mut now = std::mem::MaybeUninit::uninit();
    // SAFETY: the call writes one timespec to the supplied storage on success.
    let now = unsafe {
        if libc::clock_gettime(libc::CLOCK_REALTIME_COARSE, now.as_mut_ptr()) != 0 {
            return None;
        }
        now.assume_init()
    };
    Some(Duration::new(
        now.tv_sec.try_into().ok()?,
        now.tv_nsec.try_into().ok()?,
    ))
}

use super::{ContentHash, KeyHasher};

pub(super) fn identity(path: &Path) -> Option<ContentHash> {
    let observed = coarse_time()?;
    let meta = fs::metadata(path).ok()?;
    // Avoid reusing evidence from filesystems with second-resolution change
    // times. Restoring mtime after an edit still changes inode status time.
    if !meta.is_file() || meta.ino() == 0 || meta.ctime_nsec() == 0 {
        return None;
    }
    let changed = Duration::new(
        meta.ctime().try_into().ok()?,
        meta.ctime_nsec().try_into().ok()?,
    );
    if changed >= observed {
        return None;
    }
    let mut hash = KeyHasher::new("local-file-identity-v2");
    hash.bytes(path.as_os_str().as_encoded_bytes());
    hash.bytes(&meta.dev().to_le_bytes());
    hash.bytes(&meta.ino().to_le_bytes());
    hash.bytes(&meta.mode().to_le_bytes());
    hash.bytes(&meta.len().to_le_bytes());
    hash.bytes(&meta.mtime().to_le_bytes());
    hash.bytes(&meta.mtime_nsec().to_le_bytes());
    hash.bytes(&meta.ctime().to_le_bytes());
    hash.bytes(&meta.ctime_nsec().to_le_bytes());
    Some(hash.finish_hash())
}
