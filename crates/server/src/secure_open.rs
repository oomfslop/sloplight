//! Opens files below a validated directory, for kernels or sandboxes without openat2

use std::ffi::{CString, OsStr};
use std::fs::File;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

pub(crate) fn open_at(directory: BorrowedFd, name: &OsStr, flags: i32) -> io::Result<File> {
    let name = CString::new(name.as_bytes())?;
    let flags = flags | libc::O_CLOEXEC | libc::O_NOFOLLOW;
    let fd = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) }.into())
}

fn get_mount_id(fd: BorrowedFd) -> io::Result<u64> {
    let mut attributes = MaybeUninit::<libc::statx>::uninit();
    let result = unsafe {
        libc::statx(
            fd.as_raw_fd(),
            c"".as_ptr(),
            libc::AT_EMPTY_PATH | libc::AT_STATX_DONT_SYNC,
            libc::STATX_MNT_ID,
            attributes.as_mut_ptr(),
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    let attributes = unsafe { attributes.assume_init() };
    if attributes.stx_mask & libc::STATX_MNT_ID == 0 {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(attributes.stx_mnt_id)
}

/// Opens a file for reading without following any symlink. Every directory between has to be on
/// the filesystem of the root, belong to the owner, and be protected from the writes of others
pub fn open_beneath(
    root: BorrowedFd,
    path: &Path,
    root_device: u64,
    owner: u32,
    requires_private_directories: bool,
) -> io::Result<OwnedFd> {
    let root_mount = get_mount_id(root)?;
    let bytes = path.as_os_str().as_bytes();
    let names: Vec<_> = bytes.split(|&byte| byte == b'/').collect();
    let is_valid = bytes.len() < libc::PATH_MAX as usize
        && names.len() <= 64
        && names.iter().all(|name| {
            !matches!(*name, b"" | b"." | b"..") && name.len() <= 255 && !name.contains(&0)
        });
    let Some((leaf, directories)) = names.split_last().filter(|_| is_valid) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };

    let mut parent = None::<File>;
    for name in directories {
        let current = parent.as_ref().map_or(root, File::as_fd);
        let directory = open_at(
            current,
            OsStr::from_bytes(name),
            libc::O_PATH | libc::O_DIRECTORY,
        )?;
        let attributes = directory.metadata()?;
        let mode = attributes.mode();
        if !attributes.is_dir()
            || attributes.dev() != root_device
            || attributes.uid() != owner
            || mode & 0o7022 != 0
            || (requires_private_directories && mode & 0o777 != 0o700)
            || get_mount_id(directory.as_fd())? != root_mount
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        parent = Some(directory);
    }
    let current = parent.as_ref().map_or(root, File::as_fd);
    let flags = libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOCTTY;
    let file = open_at(current, OsStr::from_bytes(leaf), flags)?;
    if file.metadata()?.dev() != root_device || get_mount_id(file.as_fd())? != root_mount {
        return Err(io::ErrorKind::CrossesDevices.into());
    }
    Ok(file.into())
}

#[cfg(test)]
mod tests {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    #[test]
    fn opens_only_protected_files() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path();
        for (name, mode) in [
            ("private", 0o700),
            ("readable", 0o755),
            ("group", 0o770),
            ("others", 0o707),
        ] {
            let directory = path.join(name);
            fs::create_dir(&directory).unwrap();
            fs::write(directory.join("file"), name).unwrap();
            fs::set_permissions(&directory, Permissions::from_mode(mode)).unwrap();
        }
        symlink(path.join("private/file"), path.join("private/link")).unwrap();
        symlink(path.join("private"), path.join("linked")).unwrap();
        let directory = File::open(path).unwrap();
        let attributes = directory.metadata().unwrap();
        let (device, owner) = (attributes.dev(), attributes.uid());
        let absolute = path.join("private/file");
        let long = "x".repeat(256);

        let cases = [
            ("private/file", device, owner, true, true),
            ("readable/file", device, owner, false, true),
            ("readable/file", device, owner, true, false),
            ("group/file", device, owner, false, false),
            ("others/file", device, owner, false, false),
            ("private/file", device, owner + 1, true, false),
            ("private/file", device + 1, owner, true, false),
            ("private/link", device, owner, true, false),
            ("linked/file", device, owner, true, false),
            ("private/../private/file", device, owner, true, false),
            ("../file", device, owner, true, false),
            ("./private/file", device, owner, true, false),
            ("private//file", device, owner, true, false),
            ("private/", device, owner, true, false),
            ("private/file\0", device, owner, true, false),
            (absolute.to_str().unwrap(), device, owner, true, false),
            (&long, device, owner, true, false),
            ("", device, owner, true, false),
        ];
        for (name, device, owner, is_private, is_allowed) in cases {
            let result = open_beneath(directory.as_fd(), name.as_ref(), device, owner, is_private);
            assert_eq!(result.is_ok(), is_allowed, "{name}: {result:?}");
        }
    }
}
