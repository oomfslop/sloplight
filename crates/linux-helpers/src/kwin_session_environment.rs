//! Publishes the display of a KWin session to its user manager. KWin chooses the names of its
//! sockets and of the X cookie at startup, and tells them only its own Xwayland.

use std::ffi::{CStr, CString, OsStr};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::thread::sleep;
use std::time::Duration;

use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags};
use rustix::process::{getegid, geteuid, getgid, getuid};

use crate::capabilities;
use crate::process::{describe_error, execute, print_error};

const DIRECTORY_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW);

/// Empty where KWin has none
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct DisplayEnvironment {
    wayland_display: Vec<u8>,
    x_display: Vec<u8>,
    xauthority: Vec<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SessionKind {
    Desktop,
    Greeter,
}

fn is_number(value: &[u8]) -> bool {
    !value.is_empty() && value.iter().all(u8::is_ascii_digit)
}

fn is_valid_wayland_display(value: &[u8]) -> bool {
    value.strip_prefix(b"wayland-").is_some_and(is_number)
}

fn is_valid_x_display(value: &[u8]) -> bool {
    value.strip_prefix(b":").is_some_and(|value| {
        let mut parts = value.splitn(2, |byte| *byte == b'.');
        parts.all(is_number)
    })
}

fn is_xauthority_confined(runtime: &[u8], xauthority: &[u8]) -> bool {
    xauthority
        .strip_prefix(runtime)
        .and_then(|path| path.strip_prefix(b"/xauth_"))
        .is_some_and(|name| {
            !name.is_empty()
                && name
                    .iter()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(byte))
        })
}

fn parse_kwin_arguments(command_line: &[u8]) -> Option<DisplayEnvironment> {
    let arguments = command_line.strip_suffix(&[0])?;
    let mut environment = DisplayEnvironment::default();
    let mut arguments = arguments.split(|byte| *byte == 0);
    while let Some(argument) = arguments.next() {
        let (field, capacity) = match argument {
            b"--socket" => (&mut environment.wayland_display, 64),
            b"--xwayland-display" => (&mut environment.x_display, 64),
            b"--xwayland-xauthority" => (&mut environment.xauthority, libc::PATH_MAX as usize),
            _ => continue,
        };
        let value = arguments.next()?;
        if !field.is_empty() || !(1..capacity).contains(&value.len()) {
            return None;
        }
        field.extend_from_slice(value);
    }
    let DisplayEnvironment {
        wayland_display,
        x_display,
        xauthority,
    } = &environment;
    ((wayland_display.is_empty() || is_valid_wayland_display(wayland_display))
        && x_display.is_empty() == xauthority.is_empty()
        && (x_display.is_empty() || is_valid_x_display(x_display)))
    .then_some(environment)
}

/// The whole content, None if it's empty or larger
fn read_bounded(directory: BorrowedFd, path: &CStr, maximum: usize) -> Option<Vec<u8>> {
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let file = File::from(fs::openat(directory, path, flags, Mode::empty()).ok()?);
    let mut content = Vec::new();
    file.take(maximum as u64 + 1)
        .read_to_end(&mut content)
        .ok()?;
    (1..=maximum).contains(&content.len()).then_some(content)
}

fn read_unified_cgroup(process: BorrowedFd) -> Option<Vec<u8>> {
    let content = read_bounded(process, c"cgroup", 4095)?;
    let cgroup = content
        .split(|byte| *byte == b'\n')
        .find_map(|line| line.strip_prefix(b"0::"))
        .filter(|cgroup| cgroup.starts_with(b"/"))?;
    let has_parent = cgroup
        .split(|byte| *byte == b'/')
        .any(|component| component == b"..");
    (!has_parent).then(|| cgroup.to_vec())
}

fn read_real_uid(process: BorrowedFd) -> Option<u32> {
    let content = read_bounded(process, c"status", 4095)?;
    str::from_utf8(&content)
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))?
        .split_ascii_whitespace()
        .next()?
        .parse()
        .ok()
}

fn is_kwin(process: BorrowedFd) -> bool {
    match fs::readlinkat(process, c"exe", Vec::new()) {
        Ok(executable) => executable.as_c_str() == c"/usr/bin/kwin_wayland",
        // The distro KWin carries cap_sys_nice, so it runs non-dumpable and its /proc/PID/exe link
        // is readable by root only. The caller has already confined the candidate to this unit's
        // cgroup and real UID; the readable thread name is the remaining identity check.
        Err(rustix::io::Errno::ACCESS | rustix::io::Errno::PERM) => {
            read_bounded(process, c"comm", 63)
                .is_some_and(|name| name.strip_suffix(b"\n").unwrap_or(&name) == b"kwin_wayland")
        }
        Err(_) => false,
    }
}

fn get_session_kind(cgroup: &[u8]) -> Option<SessionKind> {
    match cgroup.rsplit(|byte| *byte == b'/').next()? {
        b"plasma-kwin_wayland.service" => Some(SessionKind::Desktop),
        b"plasma-login-kwin_wayland.service" => Some(SessionKind::Greeter),
        _ => None,
    }
}

/// The /proc directory of the only KWin in the unit of this process
fn find_session_kwin(uid: u32) -> Option<(OwnedFd, SessionKind)> {
    let processes = fs::open(c"/proc", DIRECTORY_FLAGS, Mode::empty()).ok()?;
    let open = |name: &CStr| fs::openat(&processes, name, DIRECTORY_FLAGS, Mode::empty()).ok();
    let own_id = CString::new(std::process::id().to_string()).unwrap();
    let cgroup = read_unified_cgroup(open(&own_id)?.as_fd())?;
    let kind = get_session_kind(&cgroup)?;
    let mut found = None;
    for entry in Dir::read_from(&processes).ok()? {
        let Ok(entry) = entry else {
            break;
        };
        let name = entry.file_name();
        if !is_number(name.to_bytes()) || name == c"1" {
            continue;
        }
        let Some(process) = open(name) else {
            continue;
        };
        // /proc/PID is root-owned for a capability-bearing process, so identify the owner through
        // the world-readable status file instead of the directory.
        let is_candidate = read_unified_cgroup(process.as_fd()).as_ref() == Some(&cgroup)
            && read_real_uid(process.as_fd()) == Some(uid)
            && is_kwin(process.as_fd());
        if is_candidate && found.replace(process).is_some() {
            return None;
        }
    }
    Some((found?, kind))
}

fn is_runtime_canonical(runtime: &[u8], uid: u32) -> bool {
    let is_root_directory = |path: &CStr| {
        fs::lstat(path).is_ok_and(|status| {
            FileType::from_raw_mode(status.st_mode) == FileType::Directory
                && status.st_uid == 0
                && status.st_mode & 0o022 == 0
        })
    };
    runtime == format!("/run/user/{uid}").as_bytes()
        && is_root_directory(c"/run")
        && is_root_directory(c"/run/user")
}

/// The runtime directory, if only its user can change it
fn open_runtime(runtime: &[u8], uid: u32) -> Option<OwnedFd> {
    let directory = fs::open(OsStr::from_bytes(runtime), DIRECTORY_FLAGS, Mode::empty()).ok()?;
    let status = fs::fstat(&directory).ok()?;
    (status.st_uid == uid && status.st_mode & 0o700 == 0o700 && status.st_mode & 0o067 == 0)
        .then_some(directory)
}

fn is_own_file(directory: BorrowedFd, name: &[u8], uid: u32, kind: FileType) -> bool {
    fs::statat(
        directory,
        OsStr::from_bytes(name),
        AtFlags::SYMLINK_NOFOLLOW,
    )
    .is_ok_and(|status| {
        FileType::from_raw_mode(status.st_mode) == kind
            && status.st_uid == uid
            && (kind == FileType::Socket || status.st_mode & 0o077 == 0)
    })
}

/// The only Wayland socket of a greeter, which has no arguments to read it from
fn find_wayland_socket(runtime: BorrowedFd, uid: u32) -> Option<Vec<u8>> {
    let mut sockets = Dir::read_from(runtime)
        .ok()?
        .map_while(Result::ok)
        .map(|entry| entry.file_name().to_bytes().to_vec())
        .filter(|name| is_valid_wayland_display(name));
    let socket = sockets.next()?;
    (sockets.next().is_none()
        && socket.len() < 64
        && is_own_file(runtime, &socket, uid, FileType::Socket))
    .then_some(socket)
}

fn read_display_environment(
    process: BorrowedFd,
    kind: SessionKind,
    runtime: &[u8],
    uid: u32,
) -> Option<DisplayEnvironment> {
    let mut environment = parse_kwin_arguments(&read_bounded(process, c"cmdline", 65536)?)?;
    let directory = open_runtime(runtime, uid)?;
    if kind == SessionKind::Greeter && environment.wayland_display.is_empty() {
        environment.wayland_display = find_wayland_socket(directory.as_fd(), uid)?;
    }
    let has_x = !environment.x_display.is_empty();
    let xauthority = environment.xauthority.strip_prefix(runtime);
    (is_valid_wayland_display(&environment.wayland_display)
        && is_own_file(
            directory.as_fd(),
            &environment.wayland_display,
            uid,
            FileType::Socket,
        )
        && has_x == (kind == SessionKind::Desktop)
        && (!has_x
            || (is_xauthority_confined(runtime, &environment.xauthority)
                && is_own_file(
                    directory.as_fd(),
                    &xauthority?[1..],
                    uid,
                    FileType::RegularFile,
                ))))
    .then_some(environment)
}

fn publish(environment: &DisplayEnvironment, runtime: &[u8]) -> io::Error {
    let mut arguments = vec![
        c"dbus-update-activation-environment",
        c"--systemd",
        c"WAYLAND_DISPLAY",
    ];
    // SAFETY: the program has one thread
    let set =
        |name: &str, value: &[u8]| unsafe { std::env::set_var(name, OsStr::from_bytes(value)) };
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none_or(|address| address.is_empty()) {
        set(
            "DBUS_SESSION_BUS_ADDRESS",
            &[b"unix:path=", runtime, b"/bus"].concat(),
        );
    }
    set("WAYLAND_DISPLAY", &environment.wayland_display);
    if !environment.x_display.is_empty() {
        set("DISPLAY", &environment.x_display);
        set("XAUTHORITY", &environment.xauthority);
        arguments.extend([c"DISPLAY", c"XAUTHORITY"]);
    }
    unsafe { libc::alarm(5) };
    execute(c"/usr/bin/dbus-update-activation-environment", &arguments)
}

pub fn run() -> i32 {
    let uid = getuid();
    if uid.is_root() || geteuid() != uid || getegid() != getgid() {
        print_error(b"vibeshine-kwin-session-environment: refusing privileged execution\n");
        return 1;
    }
    let uid = uid.as_raw();
    let runtime = match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(runtime) if !runtime.is_empty() => runtime.into_vec(),
        _ => {
            let runtime = format!("/run/user/{uid}");
            // SAFETY: the program has one thread
            unsafe { std::env::set_var("XDG_RUNTIME_DIR", &runtime) };
            runtime.into_bytes()
        }
    };
    for _ in 0..50 {
        let environment = is_runtime_canonical(&runtime, uid)
            .then(|| find_session_kwin(uid))
            .flatten()
            .and_then(|(process, kind)| {
                read_display_environment(process.as_fd(), kind, &runtime, uid)
            });
        if let Some(environment) = environment {
            let (action, error) = match capabilities::set_no_new_privileges() {
                Ok(()) => (
                    "dbus-update-activation-environment",
                    publish(&environment, &runtime),
                ),
                Err(error) => ("could not set no_new_privs", error),
            };
            let reason = describe_error(&error);
            print_error(
                format!("vibeshine-kwin-session-environment: {action}: {reason}\n").as_bytes(),
            );
            return 1;
        }
        sleep(Duration::from_millis(100));
    }
    print_error(
        b"vibeshine-kwin-session-environment: KWin did not publish valid display credentials\n",
    );
    1
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::os::unix::net::UnixListener;

    use super::*;

    #[test]
    fn only_own_credentials_that_nobody_else_can_change_are_published() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = directory.path().join("runtime");
        std::fs::create_dir(&runtime).unwrap();
        let set_mode = |path: &std::path::Path, mode| {
            std::fs::set_permissions(path, PermissionsExt::from_mode(mode)).unwrap();
        };
        set_mode(&runtime, 0o700);
        let socket = runtime.join("wayland-9");
        let listener = UnixListener::bind(&socket).unwrap();
        let cookie = runtime.join("xauth_a");
        std::fs::write(&cookie, "x").unwrap();
        set_mode(&cookie, 0o600);
        let read = |kind, arguments: &[&str]| {
            let arguments = ["kwin_wayland"].iter().chain(arguments);
            let command_line: String = arguments.map(|argument| format!("{argument}\0")).collect();
            std::fs::write(directory.path().join("cmdline"), command_line).unwrap();
            let process = File::open(directory.path()).unwrap();
            let runtime = runtime.as_os_str().as_bytes();
            read_display_environment(process.as_fd(), kind, runtime, getuid().as_raw())
        };
        let read_desktop = |display: &str, cookie: &std::path::Path| {
            let cookie = cookie.to_str().unwrap();
            let arguments = [
                "--socket",
                "wayland-9",
                "--xwayland-display",
                display,
                "--xwayland-xauthority",
                cookie,
            ];
            read(SessionKind::Desktop, &arguments)
        };
        let is_accepted = || read_desktop(":0", &cookie).is_some();

        let desktop = read_desktop(":0.1", &cookie).unwrap();
        assert_eq!(desktop.wayland_display, b"wayland-9");
        assert_eq!(desktop.x_display, b":0.1");
        assert_eq!(desktop.xauthority, cookie.as_os_str().as_bytes());
        assert_eq!(read_desktop("localhost:0", &cookie), None);
        assert_eq!(
            read_desktop(":0", &runtime.join("../runtime/xauth_a")),
            None
        );
        assert_eq!(read_desktop(":0", &socket), None);
        assert_eq!(read(SessionKind::Desktop, &["--socket", "wayland-9"]), None);

        let greeter = read(SessionKind::Greeter, &["--no-lockscreen"]).unwrap();
        assert_eq!(greeter.wayland_display, b"wayland-9");
        symlink(&socket, runtime.join("wayland-10")).unwrap();
        assert_eq!(read(SessionKind::Greeter, &["--no-lockscreen"]), None);

        for (path, unsafe_mode, mode) in [(&runtime, 0o770, 0o700), (&cookie, 0o644, 0o600)] {
            set_mode(path, unsafe_mode);
            assert!(!is_accepted());
            set_mode(path, mode);
            assert!(is_accepted());
        }
        drop(listener);
        std::fs::remove_file(&socket).unwrap();
        symlink(&cookie, &socket).unwrap();
        assert!(!is_accepted());
    }
}
