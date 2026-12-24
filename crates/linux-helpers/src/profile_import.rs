//! Copies the desktop user's profile into the staging directory of the machine host. Starts as
//! root, and reads the profile only after it became that user.

use std::ffi::{CStr, CString, OsStr};
use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::{Duration, Instant};

use nix::unistd::{Gid, Uid, User, initgroups, setresgid, setresuid};
use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags, ResolveFlags, Stat};
use rustix::io::Errno;
use rustix::process::{DumpableBehavior, set_dumpable_behavior};

use crate::capabilities;
use crate::process::{describe_error, get_arguments, print_error};

const MAXIMUM_FILE_BYTES: u64 = 67108864;
const DIRECTORY_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW);

struct Budget<'a> {
    entries: u64,
    bytes: u64,
    maximum_bytes: u64,
    deadline: Instant,
    source_device: u64,
    destination_root: BorrowedFd<'a>,
}

impl Budget<'_> {
    fn check_time(&self) -> io::Result<()> {
        if Instant::now() > self.deadline {
            return Err(Errno::TIMEDOUT.into());
        }
        Ok(())
    }

    fn charge_entry(&mut self) -> io::Result<()> {
        self.entries += 1;
        if self.entries > 16384 || self.check_time().is_err() {
            return Err(Errno::TOOBIG.into());
        }
        self.charge_bytes(4096)
    }

    fn charge_bytes(&mut self, amount: u64) -> io::Result<()> {
        if amount > self.maximum_bytes - self.bytes {
            return Err(Errno::FBIG.into());
        }
        if get_copy_budget(self.destination_root).is_ok_and(|available| amount <= available) {
            self.bytes += amount;
            return Ok(());
        }
        Err(Errno::NOSPC.into())
    }
}

/// What may be written while leaving the destination's filesystem its reserve
fn get_copy_budget(destination: BorrowedFd) -> io::Result<u64> {
    let filesystem = fs::fstatvfs(destination)?;
    let available = filesystem
        .f_bavail
        .checked_mul(filesystem.f_frsize)
        .ok_or(Errno::OVERFLOW)?;
    match available.checked_sub(536870912) {
        None | Some(0) => Err(Errno::NOSPC.into()),
        Some(bytes) => Ok(bytes.min(536870912)),
    }
}

fn is_directory_of(status: &Stat, uid: u32, gid: u32, mode: u32) -> bool {
    FileType::from_raw_mode(status.st_mode) == FileType::Directory
        && status.st_uid == uid
        && status.st_gid == gid
        && status.st_mode & 0o7777 == mode
}

fn is_destination_safe(path: &CStr, account: &User) -> bool {
    let parent = path.to_bytes().strip_suffix(b"/incoming").filter(|parent| {
        parent
            .strip_prefix(b"/var/lib/.vibeshine-profile.")
            .is_some_and(|name| name.len() == 6 && name.iter().all(u8::is_ascii_alphanumeric))
    });
    let Some(parent) = parent.map(|parent| Path::new(OsStr::from_bytes(parent))) else {
        return false;
    };
    let is_safe = |path: &Path, uid, gid, mode| {
        fs::lstat(path).is_ok_and(|status| is_directory_of(&status, uid, gid, mode))
    };
    is_safe(Path::new("/var/lib"), 0, 0, 0o755)
        && is_safe(parent, 0, 0, 0o700)
        && is_safe(
            &parent.join("incoming"),
            account.uid.as_raw(),
            account.gid.as_raw(),
            0o700,
        )
}

fn open_beneath(directory: BorrowedFd, path: &CStr, flags: OFlags) -> rustix::io::Result<OwnedFd> {
    fs::openat2(
        directory,
        path,
        flags,
        Mode::empty(),
        ResolveFlags::BENEATH
            | ResolveFlags::NO_MAGICLINKS
            | ResolveFlags::NO_SYMLINKS
            | ResolveFlags::NO_XDEV,
    )
}

fn is_same_snapshot(before: &Stat, after: &Stat) -> bool {
    let get_state = |status: &Stat| {
        (
            (status.st_dev, status.st_ino, status.st_mode),
            (status.st_uid, status.st_gid, status.st_size),
            (status.st_mtime, status.st_mtime_nsec),
            (status.st_ctime, status.st_ctime_nsec),
        )
    };
    get_state(before) == get_state(after)
}

fn copy_content(
    source: &mut File,
    destination: &mut File,
    before: &Stat,
    budget: &mut Budget,
) -> io::Result<()> {
    let mut copied = 0;
    let mut buffer = [0; 65536];
    loop {
        budget.check_time()?;
        let length = match source.read(&mut buffer) {
            Ok(0) => break,
            Ok(length) => length,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        copied += length as u64;
        if copied > MAXIMUM_FILE_BYTES {
            return Err(Errno::FBIG.into());
        }
        budget.charge_bytes(length as u64)?;
        destination.write_all(&buffer[..length])?;
    }
    let is_unchanged = copied == before.st_size as u64
        && fs::fstat(&*source).is_ok_and(|after| is_same_snapshot(before, &after));
    if !is_unchanged || destination.sync_all().is_err() {
        return Err(Errno::STALE.into());
    }
    Ok(())
}

fn copy_file(
    source_directory: BorrowedFd,
    destination_directory: BorrowedFd,
    name: &CStr,
    budget: &mut Budget,
) -> io::Result<()> {
    let mut source = File::from(open_beneath(
        source_directory,
        name,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOFOLLOW,
    )?);
    let before = fs::fstat(&source)?;
    let size = u64::try_from(before.st_size).unwrap_or(u64::MAX);
    if FileType::from_raw_mode(before.st_mode) != FileType::RegularFile
        || before.st_dev != budget.source_device
        || size > MAXIMUM_FILE_BYTES
        || size > budget.maximum_bytes - budget.bytes
    {
        return Err(Errno::PERM.into());
    }
    let mut destination = File::from(fs::openat(
        destination_directory,
        name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::RUSR | Mode::WUSR,
    )?);
    let result = copy_content(&mut source, &mut destination, &before, budget);
    if result.is_err() {
        let _ = fs::unlinkat(destination_directory, name, AtFlags::empty());
    }
    result
}

fn copy_entry(
    source_directory: BorrowedFd,
    destination_directory: BorrowedFd,
    name: &CStr,
    depth: u32,
    budget: &mut Budget,
) -> io::Result<()> {
    budget.charge_entry()?;
    let source = match open_beneath(source_directory, name, DIRECTORY_FLAGS) {
        Ok(source) => source,
        Err(Errno::NOTDIR) => {
            return copy_file(source_directory, destination_directory, name, budget);
        }
        Err(error) => return Err(error.into()),
    };
    if depth >= 32 {
        return Err(Errno::LOOP.into());
    }
    fs::mkdirat(destination_directory, name, Mode::RWXU)?;
    let destination = fs::openat(destination_directory, name, DIRECTORY_FLAGS, Mode::empty())?;
    let result = copy_directory(source.as_fd(), destination.as_fd(), depth + 1, budget);
    if result.is_err() {
        let _ = fs::unlinkat(destination_directory, name, AtFlags::REMOVEDIR);
    }
    result
}

fn copy_directory(
    source: BorrowedFd,
    destination: BorrowedFd,
    depth: u32,
    budget: &mut Budget,
) -> io::Result<()> {
    let before = fs::fstat(source)?;
    if FileType::from_raw_mode(before.st_mode) != FileType::Directory
        || before.st_dev != budget.source_device
    {
        return Err(Errno::PERM.into());
    }
    for entry in Dir::read_from(source)? {
        let entry = entry?;
        let name = entry.file_name();
        if name != c"." && name != c".." {
            copy_entry(source, destination, name, depth, budget)?;
        }
    }
    let is_unchanged = fs::fstat(source).is_ok_and(|after| is_same_snapshot(&before, &after));
    if !is_unchanged || fs::fsync(destination).is_err() {
        return Err(Errno::STALE.into());
    }
    Ok(())
}

fn drop_to_user(account: &User) -> io::Result<()> {
    let name = CString::new(account.name.as_str())?;
    set_dumpable_behavior(DumpableBehavior::NotDumpable)?;
    capabilities::clear_ambient()?;
    initgroups(&name, account.gid)?;
    setresgid(account.gid, account.gid, account.gid)?;
    setresuid(account.uid, account.uid, account.uid)?;
    capabilities::drop_all()?;
    capabilities::set_no_new_privileges()?;
    // Changing the user makes the process dumpable again
    set_dumpable_behavior(DumpableBehavior::NotDumpable)?;
    if Uid::effective() != account.uid || Gid::effective() != account.gid {
        return Err(Errno::PERM.into());
    }
    Ok(())
}

/// Fails with ENOENT without a profile, and with EEXIST if it's not clear which one to take
fn open_source_profile(home: BorrowedFd) -> io::Result<OwnedFd> {
    let mut source = None;
    for path in [c".config/vibeshine", c".config/sunshine"] {
        match open_beneath(home, path, DIRECTORY_FLAGS) {
            Err(Errno::NOENT) => {}
            Err(error) => return Err(error.into()),
            Ok(_) if source.is_some() => return Err(Errno::EXIST.into()),
            Ok(candidate) => source = Some(candidate),
        }
    }
    source.ok_or(Errno::NOENT.into())
}

struct Failure {
    message: &'static str,
    error: io::Error,
}

fn import(user: &CStr, destination_path: &CStr) -> Result<(), Failure> {
    let fail = |message| move |error| Failure { message, error };
    let refuse = |message, error: Errno| Failure {
        message,
        error: error.into(),
    };
    // SAFETY: no descriptor above standard error belongs to this process yet
    let is_closed =
        unsafe { libc::close_range(3, libc::c_uint::MAX, libc::CLOSE_RANGE_UNSHARE as i32) } == 0;
    if !is_closed {
        return Err(fail("could not close inherited descriptors")(
            io::Error::last_os_error(),
        ));
    }
    let account = user
        .to_str()
        .ok()
        .and_then(|user| User::from_name(user).ok().flatten())
        .filter(|account| account.uid.as_raw() >= 1000 && account.dir.is_absolute())
        .ok_or_else(|| refuse("invalid desktop account", Errno::INVAL))?;
    if !is_destination_safe(destination_path, &account) {
        return Err(refuse("unsafe destination staging path", Errno::PERM));
    }
    let (uid, gid) = (account.uid.as_raw(), account.gid.as_raw());
    let open = |path: &OsStr| fs::open(path, DIRECTORY_FLAGS, Mode::empty()).ok();
    let home = open(account.dir.as_os_str())
        .filter(|home| fs::fstat(home).is_ok_and(|status| status.st_uid == uid));
    let destination = open(OsStr::from_bytes(destination_path.to_bytes())).filter(|destination| {
        fs::fstat(destination).is_ok_and(|status| is_directory_of(&status, uid, gid, 0o700))
    });
    let (Some(home), Some(destination)) = (home, destination) else {
        return Err(refuse(
            "unsafe source home or destination directory",
            Errno::PERM,
        ));
    };
    drop_to_user(&account).map_err(fail("could not drop to the desktop account"))?;

    let source = match open_source_profile(home.as_fd()) {
        Ok(source) => source,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            // A first installation has no desktop profile to import. The empty staging directory
            // becomes a fresh machine profile.
            print_error(
                b"vibeshine-profile-import: no desktop profile to import; starting fresh\n",
            );
            return Ok(());
        }
        Err(error) => {
            return Err(fail(
                "could not open an unambiguous confined desktop profile (keep only the intended profile at its standard location)",
            )(error));
        }
    };
    let source_status = fs::fstat(&source)
        .ok()
        .filter(|status| status.st_uid == uid)
        .ok_or_else(|| refuse("desktop profile root is unsafe", Errno::PERM))?;
    let maximum_bytes = get_copy_budget(destination.as_fd()).map_err(fail(
        "destination filesystem lacks the required free-space reserve",
    ))?;
    let mut budget = Budget {
        entries: 0,
        bytes: 0,
        maximum_bytes,
        deadline: Instant::now() + Duration::from_secs(60),
        source_device: source_status.st_dev,
        destination_root: destination.as_fd(),
    };
    copy_directory(source.as_fd(), destination.as_fd(), 0, &mut budget)
        .map_err(fail("confined profile copy failed"))
}

pub fn run() -> i32 {
    rustix::process::umask(Mode::RWXG | Mode::RWXO);
    let (failure, code) = match &get_arguments()[..] {
        [_, user, destination] if Uid::effective().is_root() => match import(user, destination) {
            Ok(()) => return 0,
            Err(failure) => (failure, 1),
        },
        _ => {
            let failure = Failure {
                message: "usage: vibeshine-profile-import USER /var/lib/.vibeshine-profile.XXXXXX/incoming",
                error: Errno::INVAL.into(),
            };
            (failure, 2)
        }
    };
    let reason = describe_error(&failure.error);
    print_error(format!("vibeshine-profile-import: {}: {reason}\n", failure.message).as_bytes());
    code
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn only_one_real_profile_is_imported() {
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join(".config");
        let open = || {
            let home = File::open(home.path()).unwrap();
            open_source_profile(home.as_fd())
                .err()
                .and_then(|error| error.raw_os_error())
        };
        std::fs::create_dir(&config).unwrap();
        assert_eq!(open(), Some(libc::ENOENT));
        std::fs::create_dir(config.join("sunshine")).unwrap();
        assert_eq!(open(), None);
        std::fs::create_dir(config.join("vibeshine")).unwrap();
        assert_eq!(open(), Some(libc::EEXIST));
        std::fs::remove_dir(config.join("sunshine")).unwrap();
        assert_eq!(open(), None);
        symlink("vibeshine", config.join("sunshine")).unwrap();
        assert_eq!(open(), Some(libc::ENOTDIR));
    }
}
