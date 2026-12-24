use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};

use nix::unistd::{Gid, Uid, User, getgrouplist};

/// The desktop or greeter session that the controller has bound this generation to
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionIdentity {
    session: CString,
    pub role: CString,
    backend: CString,
    compositor: CString,
    pub user: CString,
    pub home: CString,
    pub runtime: CString,
    pub wayland_display: CString,
    pub x_display: CString,
    pub xauthority: CString,
    pub generation: u64,
    pub uid: u32,
    pub gid: u32,
    pub groups: Vec<u32>,
}

pub fn is_safe_text(value: &[u8], maximum: usize, allow_empty: bool) -> bool {
    (allow_empty || !value.is_empty())
        && value.len() <= maximum
        && value.iter().all(|byte| *byte >= 0x20 && *byte != 0x7f)
}

pub fn parse_number(value: &[u8], minimum: u64, maximum: u64) -> Option<u64> {
    if !value.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let number = str::from_utf8(value).ok()?.parse().ok()?;
    (minimum..=maximum).contains(&number).then_some(number)
}

pub fn has_numeric_suffix(value: &[u8], prefix: &[u8]) -> bool {
    value
        .strip_prefix(prefix)
        .is_some_and(|suffix| !suffix.is_empty() && suffix.iter().all(u8::is_ascii_digit))
}

/// Reads a file that only root can change and only the service can read
pub fn read_protected_file(path: &str, service_gid: u32, maximum: u64) -> io::Result<Vec<u8>> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let attributes = File::metadata(&file)?;
    if !attributes.is_file()
        || attributes.uid() != 0
        || attributes.gid() != service_gid
        || attributes.mode() & 0o777 != 0o640
        || attributes.len() > maximum
    {
        return Err(io::Error::from_raw_os_error(libc::EPERM));
    }
    let mut content = Vec::new();
    file.read_to_end(&mut content)?;
    Ok(content)
}

pub fn split_lines(content: &[u8]) -> impl Iterator<Item = &[u8]> {
    content.split_inclusive(|byte| *byte == b'\n').map(|line| {
        let end = line
            .iter()
            .position(|byte| matches!(byte, b'\r' | b'\n' | 0));
        &line[..end.unwrap_or(line.len())]
    })
}

fn is_valid_x_display(value: &[u8]) -> bool {
    let is_number = |part: &[u8]| !part.is_empty() && part.iter().all(u8::is_ascii_digit);
    let Some(value) = value.strip_prefix(b":") else {
        return false;
    };
    match value.iter().position(|byte| *byte == b'.') {
        Some(dot) => is_number(&value[..dot]) && is_number(&value[dot + 1..]),
        None => is_number(value),
    }
}

impl SessionIdentity {
    /// The session that the controller has published, if it's still of this generation
    pub fn load(service_gid: u32, generation: u64) -> Option<Self> {
        let content = read_protected_file("/run/vibeshine/session.env", service_gid, 8192).ok()?;
        let mut identity = Self::parse(&content)?;
        (identity.generation == generation && identity.matches_account()).then_some(identity)
    }

    pub fn parse(content: &[u8]) -> Option<Self> {
        let mut fields: Vec<(&[u8], &[u8])> = Vec::new();
        for line in split_lines(content) {
            let separator = line.iter().position(|byte| *byte == b'=')?;
            let field = (&line[..separator], &line[separator + 1..]);
            if fields.iter().any(|(name, _)| *name == field.0) {
                return None;
            }
            fields.push(field);
        }
        let mut take = |name: &str| {
            let index = fields
                .iter()
                .position(|(field, _)| *field == name.as_bytes())?;
            Some(fields.swap_remove(index).1)
        };
        let to_text = |value: &[u8], maximum, allow_empty| {
            is_safe_text(value, maximum, allow_empty).then(|| CString::new(value).unwrap())
        };
        let path_maximum = libc::PATH_MAX as usize - 1;
        let (backend, compositor) = match (take("backend"), take("compositor")) {
            (None, None) => (c"kwin".to_owned(), CString::default()),
            (Some(backend), Some(compositor)) => {
                (to_text(backend, 15, false)?, to_text(compositor, 95, true)?)
            }
            _ => return None,
        };
        let groups: Vec<u32> = take("groups")?
            .split(|byte| *byte == b',')
            .filter(|group| !group.is_empty())
            .map(|group| parse_number(group, 1, u32::MAX.into()).map(|group| group as u32))
            .collect::<Option<_>>()?;
        let identity = Self {
            session: to_text(take("session")?, 127, false)?,
            role: to_text(take("role")?, 15, false)?,
            backend,
            compositor,
            user: to_text(take("user")?, 63, false)?,
            home: to_text(take("home")?, path_maximum, false)?,
            runtime: to_text(take("runtime")?, path_maximum, false)?,
            wayland_display: to_text(take("display")?, 63, false)?,
            x_display: to_text(take("xdisplay")?, 63, true)?,
            xauthority: to_text(take("xauthority")?, path_maximum, true)?,
            generation: parse_number(take("generation")?, 1, u64::MAX)?,
            uid: parse_number(take("uid")?, 1, u32::MAX.into())? as u32,
            gid: parse_number(take("gid")?, 1, u32::MAX.into())? as u32,
            groups,
        };
        let is_identifier = |byte: &u8| byte.is_ascii_alphanumeric() || b"_-.".contains(byte);
        (fields.is_empty()
            && (1..=128).contains(&identity.groups.len())
            && identity.has_valid_backend()
            && identity.session.as_bytes().iter().all(is_identifier)
            && (identity.is_desktop() || identity.role.as_c_str() == c"greeter")
            && identity.runtime.as_bytes() == format!("/run/user/{}", identity.uid).as_bytes()
            && has_numeric_suffix(identity.wayland_display.as_bytes(), b"wayland-")
            && (identity.x_display.is_empty() || is_valid_x_display(identity.x_display.as_bytes()))
            && (!identity.is_desktop()
                || identity.is_hyprland()
                || (!identity.x_display.is_empty() && !identity.xauthority.is_empty())))
        .then_some(identity)
    }

    /// Whether the system knows the user by exactly these names, directories and groups
    fn matches_account(&mut self) -> bool {
        let Ok(Some(account)) = User::from_uid(Uid::from_raw(self.uid)) else {
            return false;
        };
        let Ok(expected) = getgrouplist(&self.user, Gid::from_raw(self.gid)) else {
            return false;
        };
        let mut expected: Vec<u32> = expected.into_iter().map(Gid::as_raw).collect();
        expected.sort_unstable();
        self.groups.sort_unstable();
        account.name.as_bytes() == self.user.as_bytes()
            && account.gid.as_raw() == self.gid
            && account.dir.as_os_str().as_bytes() == self.home.as_bytes()
            && self.groups == expected
            && self.groups.windows(2).all(|pair| pair[0] != pair[1])
    }

    pub fn is_desktop(&self) -> bool {
        self.role.as_c_str() == c"desktop"
    }

    pub fn is_hyprland(&self) -> bool {
        self.backend.as_c_str() == c"hyprland-kms" && self.is_desktop()
    }

    fn has_valid_backend(&self) -> bool {
        if self.backend.as_c_str() == c"kwin" {
            return self.compositor.is_empty();
        }
        let Some((instance, process)) = self.compositor.as_bytes().split_at_checked(32) else {
            return false;
        };
        let Some(process) = process.strip_prefix(b"-") else {
            return false;
        };
        let Some(separator) = process.iter().position(|byte| *byte == b'-') else {
            return false;
        };
        self.is_hyprland()
            && instance != [b'0'; 32]
            && instance
                .iter()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            && parse_number(&process[..separator], 1, i32::MAX as u64).is_some()
            && parse_number(&process[separator + 1..], 1, u64::MAX).is_some()
            // Hyprland's Xwayland has no Xauthority; the controller binds any display.
            && self.xauthority.is_empty()
    }

    pub fn validate_endpoints(&self) -> io::Result<()> {
        let path = |name: &CStr| {
            let mut path = self.runtime.as_bytes().to_vec();
            path.push(b'/');
            path.extend_from_slice(name.to_bytes());
            path
        };
        let read = |path: &[u8]| fs::symlink_metadata(OsStr::from_bytes(path));
        let runtime = read(self.runtime.as_bytes())?;
        let mut is_valid =
            runtime.is_dir() && runtime.uid() == self.uid && runtime.mode() & 0o777 == 0o700;
        for socket in [self.wayland_display.as_c_str(), c"bus"] {
            let socket = read(&path(socket))?;
            is_valid &= socket.file_type().is_socket() && socket.uid() == self.uid;
        }
        if self.xauthority.is_empty() {
            is_valid &= !self.is_desktop() || self.is_hyprland();
        } else {
            is_valid &= self.is_xauthority_confined();
            let xauthority = read(self.xauthority.as_bytes())?;
            is_valid &= xauthority.is_file()
                && xauthority.uid() == self.uid
                && xauthority.mode() & 0o077 == 0;
        }
        if !is_valid {
            return Err(io::Error::from_raw_os_error(libc::EPERM));
        }
        Ok(())
    }

    fn is_xauthority_confined(&self) -> bool {
        self.xauthority
            .as_bytes()
            .strip_prefix(self.runtime.as_bytes())
            .and_then(|path| path.strip_prefix(b"/"))
            .is_some_and(|path| {
                path.split(|byte| *byte == b'/')
                    .all(|component| component != b"..")
            })
    }
}

#[cfg(test)]
pub mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    use super::*;

    const DESKTOP: &str = "session=c1\ngeneration=42\nrole=desktop\nuser=player\nuid=1000\ngid=1000\nhome=/home/player\nruntime=/run/user/1000\ndisplay=wayland-0\nxdisplay=:0\nxauthority=/run/user/1000/xauth_a\ngroups=1000,44\n";
    const HYPRLAND: &str =
        "backend=hyprland-kms\ncompositor=1234567890abcdef1234567890abcdef-42-123\n";

    pub fn create_desktop() -> SessionIdentity {
        SessionIdentity::parse(DESKTOP.as_bytes()).unwrap()
    }

    pub fn create_greeter() -> SessionIdentity {
        let greeter = DESKTOP
            .replace("role=desktop", "role=greeter")
            .replace("xdisplay=:0", "xdisplay=")
            .replace("/run/user/1000/xauth_a", "");
        SessionIdentity::parse(greeter.as_bytes()).unwrap()
    }

    pub fn create_hyprland(x_display: &str) -> SessionIdentity {
        let hyprland = DESKTOP
            .replace("xdisplay=:0", &format!("xdisplay={x_display}"))
            .replace("/run/user/1000/xauth_a", "");
        SessionIdentity::parse(format!("{hyprland}{HYPRLAND}").as_bytes()).unwrap()
    }

    #[test]
    fn a_session_that_the_controller_would_not_publish_is_refused() {
        for (from, to) in [
            ("session=c1", "session=a/b"),
            ("session=c1\n", ""),
            ("role=desktop", "role=admin"),
            ("uid=1000", "uid=0"),
            ("uid=1000", "uid=1000x"),
            ("runtime=/run/user/1000", "runtime=/run/user/1001"),
            ("display=wayland-0", "display=../bus"),
            ("xdisplay=:0", "xdisplay=:0.bad"),
            ("xauthority=/run/user/1000/xauth_a", "xauthority="),
            ("groups=1000,44", "groups="),
            ("groups=1000,44", "groups=1000,0"),
            ("groups=1000,44\n", "groups=1000,44\nuid=1000\n"),
            ("groups=1000,44\n", "groups=1000,44\nother=1\n"),
            ("groups=1000,44\n", "groups=1000,44\n\n"),
            ("groups=1000,44\n", "groups=1000,44\nbackend=kwin\n"),
        ] {
            let changed = DESKTOP.replacen(from, to, 1);
            assert_ne!(changed, DESKTOP);
            assert_eq!(SessionIdentity::parse(changed.as_bytes()), None, "{to:?}");
        }
        let with_xauthority = format!("{DESKTOP}{HYPRLAND}");
        assert_eq!(SessionIdentity::parse(with_xauthority.as_bytes()), None);
    }

    #[test]
    fn endpoints_that_others_can_change_are_refused() {
        let directory = tempfile::tempdir().unwrap();
        let get_path = |name| directory.path().join(name);
        let sockets = ["wayland-0", "bus"].map(|name| UnixListener::bind(get_path(name)).unwrap());
        let cookie = get_path("xauth_a");
        fs::write(&cookie, "x").unwrap();
        let to_text = |path: &std::path::Path| CString::new(path.as_os_str().as_bytes()).unwrap();
        let mut identity = SessionIdentity {
            uid: Uid::current().as_raw(),
            runtime: to_text(directory.path()),
            xauthority: to_text(&cookie),
            ..create_desktop()
        };
        for (runtime_mode, cookie_mode, is_valid) in [
            (0o700, 0o600, true),
            (0o750, 0o600, false),
            (0o701, 0o600, false),
            (0o700, 0o640, false),
            (0o700, 0o604, false),
        ] {
            fs::set_permissions(directory.path(), PermissionsExt::from_mode(runtime_mode)).unwrap();
            fs::set_permissions(&cookie, PermissionsExt::from_mode(cookie_mode)).unwrap();
            assert_eq!(identity.validate_endpoints().is_ok(), is_valid);
        }
        fs::set_permissions(&cookie, PermissionsExt::from_mode(0o600)).unwrap();
        assert!(identity.validate_endpoints().is_ok());
        identity.uid += 1;
        assert!(identity.validate_endpoints().is_err());
        identity.uid -= 1;
        drop(sockets);
        fs::remove_file(get_path("bus")).unwrap();
        fs::write(get_path("bus"), "").unwrap();
        assert!(identity.validate_endpoints().is_err());
    }

    #[test]
    fn the_xauthority_cannot_leave_the_runtime_directory() {
        let mut identity = create_desktop();
        assert!(identity.is_xauthority_confined());
        for path in [
            c"/run/user/1000/../1001/xauth_a",
            c"/run/user/1000/cache/..",
            c"/run/user/10001/xauth_a",
            c"/run/user/1000",
        ] {
            identity.xauthority = path.into();
            assert!(!identity.is_xauthority_confined());
        }
    }
}
