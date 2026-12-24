//! The capabilities of the process, which are effective for as short as possible

use std::fmt;
use std::io;
use std::marker::PhantomData;
use std::process;

use log::error;

const VERSION_3: u32 = 0x2008_0522;

#[repr(u32)]
#[derive(Clone, Copy)]
pub enum Capability {
    SysAdmin = 1 << 21,
    SysNice = 1 << 23,
}

/// Those the server can have
pub const ALL: [Capability; 2] = [Capability::SysAdmin, Capability::SysNice];

#[repr(C)]
struct Header {
    version: u32,
    pid: i32,
}

/// The low and the high 32 capabilities
type Sets = [Set; 2];

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Set {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

fn read() -> io::Result<Sets> {
    let mut header = Header {
        version: VERSION_3,
        pid: 0,
    };
    let mut sets = Sets::default();
    if unsafe { libc::syscall(libc::SYS_capget, &mut header, sets.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(sets)
}

fn write(sets: &Sets) -> io::Result<()> {
    let mut header = Header {
        version: VERSION_3,
        pid: 0,
    };
    if unsafe { libc::syscall(libc::SYS_capset, &mut header, sets.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Whether no capability is effective, and nothing else changed
fn clear_effective() -> bool {
    let Ok(mut sets) = read() else {
        return false;
    };
    for set in &mut sets {
        set.effective = 0;
    }
    write(&sets).is_ok() && read().is_ok_and(|verified| verified == sets)
}

/// Whether any of them can be used
pub fn is_permitted(capabilities: &[Capability]) -> bool {
    let sets = read()
        .inspect_err(|e| error!("Failed to get process capabilities: {e}"))
        .unwrap_or_default();
    capabilities
        .iter()
        .any(|capability| (sets[0].effective | sets[0].permitted) & *capability as u32 != 0)
}

/// Drops them for good, or only makes them ineffective
pub fn relinquish(capabilities: &[Capability], keeps_permitted: bool) -> io::Result<()> {
    let mut sets = read()?;
    for capability in capabilities {
        sets[0].effective &= !(*capability as u32);
        if !keeps_permitted {
            sets[0].permitted &= !(*capability as u32);
        }
    }
    write(&sets)?;
    if read()? != sets {
        return Err(io::Error::other(
            "other capabilities are set than were asked for",
        ));
    }
    // It's off for executables with capabilities. KWin looks at /proc/<pid>/exe to allow its
    // privileged protocols.
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 1) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn abort(operation: &str) -> ! {
    eprintln!("Vibeshine capability safety failure while {operation}; aborting.");
    process::abort()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RaiseError {
    /// The process may not have the capability
    Unavailable,
    Failed,
}

impl fmt::Display for RaiseError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Self::Unavailable => "the capability is not permitted",
            Self::Failed => "the capability could not be raised safely",
        })
    }
}

fn fail(error: io::Error, operation: &str) -> io::Error {
    eprintln!("Vibeshine: capability sanitization failed while {operation}");
    error
}

fn deny(operation: &str) -> io::Error {
    fail(io::Error::from_raw_os_error(libc::EPERM), operation)
}

fn call_prctl(option: libc::c_int, arguments: [libc::c_ulong; 4]) -> io::Result<libc::c_int> {
    let [a, b, c, d] = arguments;
    match unsafe { libc::prctl(option, a, b, c, d) } {
        -1 => Err(io::Error::last_os_error()),
        result => Ok(result),
    }
}

fn apply(sets: &Sets, applying: &str, verifying: &str) -> io::Result<()> {
    write(sets).map_err(|e| fail(e, applying))?;
    match read() {
        Ok(verified) if verified == *sets => Ok(()),
        Ok(_) => Err(deny(verifying)),
        Err(e) => Err(fail(e, verifying)),
    }
}

/// Removes inherited execution privilege, before configuration or logging is parsed. Only
/// the machine host keeps capabilities, which it can raise later.
pub fn sanitize_at_startup() -> io::Result<()> {
    let entry = read().map_err(|e| fail(e, "reading the capability sets"))?;

    // User managers may pass capabilities such as CAP_WAKE_ALARM in the
    // inheritable set even though the process has no permitted or effective
    // privilege. Ambient capabilities require a matching permitted bit, so an
    // otherwise-empty entry context is still unprivileged. Clear inherited
    // bits without imposing no_new_privs on ordinary child applications, whose
    // launchers may need their own setuid/file-capability transitions.
    if entry
        .iter()
        .all(|set| set.effective == 0 && set.permitted == 0)
    {
        return apply(
            &Sets::default(),
            "clearing inherited unprivileged capabilities",
            "verifying the unprivileged capability set",
        );
    }

    call_prctl(
        libc::PR_CAP_AMBIENT,
        [libc::PR_CAP_AMBIENT_CLEAR_ALL as _, 0, 0, 0],
    )
    .map_err(|e| fail(e, "clearing ambient capabilities"))?;

    // A privileged machine host must enter exactly as packaged: both allowed
    // capabilities permitted, with no effective or inheritable capabilities.
    // Reject rather than normalize any broader or partial execution context.
    let mut retained = Sets::default();
    retained[0].permitted = Capability::SysAdmin as u32 | Capability::SysNice as u32;
    if entry[0].permitted & retained[0].permitted != retained[0].permitted {
        return Err(deny("verifying both required permitted capabilities"));
    }
    if entry != retained {
        return Err(deny("verifying the exact entry capability set"));
    }
    apply(
        &retained,
        "applying the sanitized capability set",
        "verifying the sanitized capability set",
    )?;

    // PR_CAP_AMBIENT_CLEAR_ALL is authoritative for capabilities newer than
    // the build headers. Probe the runtime namespace as well so startup fails
    // if the kernel reports any ambient capability still raised.
    for capability in 0.. {
        let ambient = call_prctl(
            libc::PR_CAP_AMBIENT,
            [libc::PR_CAP_AMBIENT_IS_SET as _, capability, 0, 0],
        );
        match ambient {
            Ok(0) if capability < 4096 => {}
            Ok(_) => {
                return Err(deny("verifying that ambient capabilities are empty"));
            }
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) => break,
            Err(e) => return Err(fail(e, "probing the runtime ambient capability limit")),
        }
    }
    call_prctl(libc::PR_SET_NO_NEW_PRIVS, [1, 0, 0, 0])
        .map_err(|e| fail(e, "setting no_new_privs"))?;
    match call_prctl(libc::PR_GET_NO_NEW_PRIVS, [0; 4]) {
        Ok(1) => Ok(()),
        Ok(_) => Err(deny("verifying no_new_privs")),
        Err(e) => Err(fail(e, "verifying no_new_privs")),
    }
}

/// False if the process may not go on
#[unsafe(no_mangle)]
extern "C" fn rust_linux_sanitize_capabilities() -> bool {
    sanitize_at_startup()
        .inspect_err(|e| eprintln!("Vibeshine: failed to sanitize Linux startup capabilities: {e}"))
        .is_ok()
}

/// Makes no capability effective when it goes out of scope, on the thread that made it
pub struct Raised(PhantomData<*const ()>);

impl Raised {
    pub fn raise(capability: Capability) -> Result<Self, RaiseError> {
        let mut sets = read().map_err(|_| RaiseError::Failed)?;
        if sets[0].permitted & capability as u32 == 0 {
            return Err(RaiseError::Unavailable);
        }
        sets[0].effective = capability as u32;
        sets[1].effective = 0;
        if write(&sets).is_err() {
            if !clear_effective() {
                abort("clearing effective capabilities after a failed raise");
            }
            return Err(RaiseError::Failed);
        }
        if read().ok() != Some(sets) {
            clear_effective();
            abort("verifying the exact raised capability set");
        }
        Ok(Self(PhantomData))
    }
}

impl Drop for Raised {
    fn drop(&mut self) {
        if !clear_effective() {
            abort("clearing and verifying effective capabilities at scope exit");
        }
    }
}
