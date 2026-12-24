//! The lock that admits one display borrow or mutation at a time, and its durable marker of an
//! operation whose completion is unknown

use std::ffi::OsStr;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use rustix::fs::{self, FileType, FlockOperation, Mode, OFlags};

/// Where the broker's worker keeps the lock for the display power helper
pub const LOCK_FD: i32 = 198;
pub const LOCK_VARIABLE: &str = "VIBESHINE_DISPLAY_MUTATION_LOCK_FD";
const IDENTITY_VERSION: u32 = 2;

pub fn is_valid_context(context: &[u8]) -> bool {
    context.len() == 32
        && context
            .iter()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn encode_identity(context: &[u8; 32]) -> [u8; 40] {
    let mut identity = [0; 40];
    identity[..4].copy_from_slice(&IDENTITY_VERSION.to_ne_bytes());
    identity[8..].copy_from_slice(context);
    identity
}

fn is_lock_file(fd: impl AsFd) -> bool {
    fs::fstat(fd).is_ok_and(|status| {
        FileType::from_raw_mode(status.st_mode) == FileType::RegularFile
            && status.st_uid == 0
            && status.st_nlink == 1
            && status.st_mode & 0o777 == 0o600
    })
}

pub fn open_lock() -> Option<OwnedFd> {
    let lock = fs::open(
        "/run/vibeshine/display-mutation.lock",
        OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    is_lock_file(&lock).then_some(lock)
}

/// The descriptor of the lock, if it's open. Nothing closes it before the process ends.
pub fn get_shared_lock() -> Option<BorrowedFd<'static>> {
    let is_open = unsafe { libc::fcntl(LOCK_FD, libc::F_GETFD) } >= 0;
    is_open.then(|| unsafe { BorrowedFd::borrow_raw(LOCK_FD) })
}

/// None without a broker, and an error for anything other than its lock
pub fn get_inherited_lock() -> io::Result<Option<BorrowedFd<'static>>> {
    match std::env::var_os(LOCK_VARIABLE) {
        None => Ok(None),
        Some(value) if value == OsStr::new("198") => match get_shared_lock() {
            Some(lock) if is_lock_file(lock) => Ok(Some(lock)),
            _ => Err(io::Error::from_raw_os_error(libc::EBADF)),
        },
        Some(_) => Err(io::Error::from_raw_os_error(libc::EBADF)),
    }
}

/// An empty, correctly opened file is the only clean state. Every non-empty, malformed,
/// unreadable, or short-write result is a sticky fail-closed marker.
fn is_marker_clean(lock: BorrowedFd) -> bool {
    fs::fstat(lock).is_ok_and(|status| {
        FileType::from_raw_mode(status.st_mode) == FileType::RegularFile && status.st_size == 0
    })
}

/// Persist uncertainty before ACK or native mutation. Extending first means a short/failed marker
/// write leaves a non-empty file that every later admission rejects; a failed sync aborts before
/// the caller can start the operation.
fn mark_uncertain(lock: BorrowedFd) -> bool {
    is_marker_clean(lock)
        && fs::ftruncate(lock, 1).is_ok()
        && rustix::io::pwrite(lock, b"?", 0) == Ok(1)
        && fs::fdatasync(lock).is_ok()
}

/// Clearing is only called after a confirmed no-op or clean completion. If truncation/sync cannot
/// be confirmed, the caller remains fenced when the marker persists; if truncation reached disk,
/// the operation was known clean.
pub fn clear_uncertainty(lock: BorrowedFd) -> bool {
    fs::ftruncate(lock, 0).is_ok() && fs::fdatasync(lock).is_ok()
}

/// Upgrade the already-durable '?' to a diagnostic permanent marker. Both values fence; a failed
/// update cannot restore the empty state.
pub fn poison(lock: BorrowedFd) {
    if fs::fstat(lock).is_ok_and(|status| status.st_size == 1)
        && rustix::io::pwrite(lock, b"!", 0) == Ok(1)
    {
        let _ = fs::fdatasync(lock);
    }
}

/// Borrow publication and native mutation both retain exclusive admission until a clean
/// RELEASE/completion. This makes the durable marker unambiguous across restart and avoids
/// admitting a second lease beside an uncertain one.
pub fn acquire_lock(lock: BorrowedFd) -> bool {
    if fs::flock(lock, FlockOperation::NonBlockingLockExclusive).is_err() {
        return false;
    }
    if !mark_uncertain(lock) {
        release_lock(lock);
        return false;
    }
    true
}

pub fn release_lock(lock: BorrowedFd) {
    let _ = fs::flock(lock, FlockOperation::Unlock);
}

#[cfg(test)]
mod tests {
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::os::unix::fs::FileExt;

    use super::*;

    fn open(path: &std::path::Path) -> File {
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap()
    }

    #[test]
    fn an_unconfirmed_operation_blocks_every_later_one() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let owner = open(file.path());
        assert!(acquire_lock(owner.as_fd()));
        let mut marker = [0; 2];
        assert_eq!(owner.read_at(&mut marker, 0).unwrap(), 1);
        assert_eq!(marker[0], b'?');
        let contender = open(file.path());
        assert!(!acquire_lock(contender.as_fd()));
        assert!(clear_uncertainty(owner.as_fd()));
        release_lock(owner.as_fd());
        assert!(acquire_lock(contender.as_fd()));
        drop((owner, contender));
        assert!(!acquire_lock(open(file.path()).as_fd()));
    }

    #[test]
    fn a_marker_that_cannot_be_written_or_understood_denies_admission() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        assert!(!acquire_lock(File::open(file.path()).unwrap().as_fd()));
        for content in [&b"x"[..], b"!"] {
            file.write_all(content).unwrap();
            assert!(!acquire_lock(open(file.path()).as_fd()));
        }
    }
}
