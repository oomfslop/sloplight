use std::fs::File;
use std::mem;
use std::path::PathBuf;

/// boost::program_options::split_unix: blanks separate, either quote groups, a backslash escapes
/// a quote, a backslash or n. None on another escape.
#[cfg(not(windows))]
pub fn split_unix(cmd: &str) -> Option<Vec<String>> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut chars = cmd.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next()? {
                'n' => current.push('\n'),
                c @ ('\\' | '\'' | '"') => current.push(c),
                _ => return None,
            },
            '\'' | '"' => quoted = !quoted,
            ' ' | '\t' if !quoted => {
                if !current.is_empty() {
                    parts.push(mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }
    Some(parts)
}

/// boost::program_options::split_winmain, the MSVC runtime's rules
#[cfg(windows)]
pub fn split_winmain(cmd: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let cmd = cmd.trim_start_matches(|c: char| c.is_ascii_whitespace());
    if cmd.is_empty() {
        return parts;
    }
    let mut current = String::new();
    let mut quoted = false;
    let mut empty_quote = false;
    let mut backslashes = 0;
    let mut chars = cmd.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                current.extend(std::iter::repeat_n('\\', backslashes / 2));
                if backslashes % 2 == 0 {
                    empty_quote = quoted && current.is_empty();
                    quoted = !quoted;
                } else {
                    current.push('"');
                }
                backslashes = 0;
            }
            '\\' => backslashes += 1,
            c => {
                current.extend(std::iter::repeat_n('\\', mem::take(&mut backslashes)));
                if c.is_ascii_whitespace() && !quoted {
                    parts.push(mem::take(&mut current));
                    empty_quote = false;
                    while chars.next_if(char::is_ascii_whitespace).is_some() {}
                } else {
                    current.push(c);
                }
            }
        }
    }
    current.extend(std::iter::repeat_n('\\', backslashes));
    if !current.is_empty() || quoted || empty_quote {
        parts.push(current);
    }
    parts
}

/// Finds the executable on this process's PATH, like Boost.Process
pub fn search_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    #[cfg(windows)]
    let extensions: Vec<String> = std::env::var("PATHEXT")
        .unwrap_or_default()
        .split(';')
        .filter(|extension| !extension.is_empty())
        .map(str::to_owned)
        .collect();
    std::env::split_paths(&path).find_map(|directory| {
        let candidate = directory.join(name);
        #[cfg(windows)]
        {
            let is_file = |path: &PathBuf| path.is_file();
            if is_file(&candidate) {
                return Some(candidate);
            }
            extensions
                .iter()
                .map(|extension| directory.join(format!("{name}{extension}")))
                .find(is_file)
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            candidate
                .metadata()
                .is_ok_and(|metadata| {
                    metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
                })
                .then_some(candidate)
        }
    })
}

/// Opens the app's output log for appending, shared so a detached command of an earlier launch
/// can keep writing to it
pub fn open_output(path: &str) -> Option<File> {
    let file = File::options().append(true).create(true).open(path).ok()?;
    #[cfg(windows)]
    let file = make_inheritable(file);
    Some(file)
}

/// Only inheritable handles can be passed to a child
#[cfg(windows)]
pub fn make_inheritable(file: File) -> File {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::{HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation};
    unsafe {
        let _ = SetHandleInformation(
            HANDLE(file.as_raw_handle()),
            HANDLE_FLAG_INHERIT.0,
            HANDLE_FLAG_INHERIT,
        );
    }
    file
}

pub use platform::*;

#[cfg(unix)]
mod platform {
    use std::fs::File;
    use std::io;
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::{Command, ExitStatus, Stdio};
    use std::sync::{LazyLock, Mutex, PoisonError};
    #[cfg(target_os = "linux")]
    use std::time::{Duration, Instant};

    use log::{debug, warn};

    pub struct Child {
        child: std::process::Child,
        status: Option<ExitStatus>,
        /// Someone else collected its exit status
        reaped: bool,
    }

    /// For the termination signals: the server blocks them, and a child would inherit that
    pub fn reset_signal_mask(command: &mut Command) {
        unsafe {
            command.pre_exec(|| {
                let mut signals = std::mem::zeroed();
                libc::sigemptyset(&mut signals);
                match libc::sigprocmask(libc::SIG_SETMASK, &signals, std::ptr::null_mut()) {
                    0 => Ok(()),
                    _ => Err(io::Error::last_os_error()),
                }
            })
        };
    }

    static DETACHED: LazyLock<Mutex<Vec<std::process::Child>>> = LazyLock::new(Default::default);

    /// Collects the exit status of detached children that have exited
    pub fn reap_detached() {
        DETACHED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain_mut(|child| matches!(child.try_wait(), Ok(None)));
    }

    impl Child {
        pub fn is_running(&mut self) -> bool {
            if self.status.is_some() || self.reaped {
                return false;
            }
            match self.child.try_wait() {
                Ok(status) => {
                    self.status = status;
                    status.is_none()
                }
                Err(e) => {
                    self.reaped = e.raw_os_error() == Some(libc::ECHILD);
                    false
                }
            }
        }

        pub fn wait(&mut self) -> io::Result<i32> {
            if self.reaped {
                return Err(io::Error::from_raw_os_error(libc::ECHILD));
            }
            let status = match self.status {
                Some(status) => status,
                None => *self.status.insert(self.child.wait()?),
            };
            Ok(self.get_exit_code_of(status))
        }

        fn get_exit_code_of(&self, status: ExitStatus) -> i32 {
            status.code().or(status.signal()).unwrap_or(-1)
        }

        pub fn get_exit_code(&self) -> i64 {
            if self.reaped {
                return -1;
            }
            self.status.map_or(0, |status| i64::from(status.into_raw()))
        }

        pub fn get_pid(&self) -> u32 {
            self.child.id()
        }

        pub fn detach(mut self) {
            if self.status.is_none() && !self.reaped && matches!(self.child.try_wait(), Ok(None)) {
                DETACHED
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(self.child);
            }
        }
    }

    /// The process group of the app's command
    #[derive(Default)]
    pub struct Group(libc::pid_t);

    impl Group {
        pub fn is_running(&self) -> bool {
            if self.0 <= 0 {
                return false;
            }
            #[cfg(target_os = "linux")]
            {
                // The control thread may poll once per input packet: a running group is
                // trusted for a while, an exited one is always checked again
                static RUNNING: Mutex<(libc::pid_t, Option<Instant>)> = Mutex::new((0, None));
                let now = Instant::now();
                let mut cached = RUNNING.lock().unwrap_or_else(PoisonError::into_inner);
                if cached.0 == self.0 && cached.1.is_some_and(|until| now < until) {
                    return true;
                }
                let running = is_group_running(self.0);
                *cached = (
                    if running { self.0 } else { 0 },
                    Some(now + Duration::from_millis(250)),
                );
                running
            }
            #[cfg(not(target_os = "linux"))]
            {
                unsafe { libc::waitpid(-self.0, std::ptr::null_mut(), libc::WNOHANG) >= 0 }
            }
        }

        pub fn request_exit(&self) -> bool {
            if unsafe { libc::kill(-self.0, libc::SIGTERM) } == 0
                || io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            {
                debug!("Successfully sent SIGTERM to process group: {}", self.0);
                true
            } else {
                warn!(
                    "Unable to send SIGTERM to process group [{}]: {}",
                    self.0,
                    io::Error::last_os_error().raw_os_error().unwrap_or(0)
                );
                false
            }
        }

        pub fn terminate(&mut self) {
            if self.0 > 0 {
                unsafe { libc::kill(-self.0, libc::SIGKILL) };
            }
            self.0 = 0;
        }

        /// Lets go of the group, ending its processes unless kept
        pub fn reset(&mut self, _keep_processes: bool) {
            self.0 = 0;
        }
    }

    /// Scans /proc without collecting anyone's exit status
    #[cfg(target_os = "linux")]
    fn is_group_running(group: libc::pid_t) -> bool {
        let Ok(entries) = std::fs::read_dir("/proc") else {
            // An unreadable procfs can't prove the group exited
            return unsafe { libc::kill(-group, 0) } == 0
                || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
        };
        entries.flatten().any(|entry| {
            if !entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.parse::<u32>().is_ok())
            {
                return false;
            }
            // A process may vanish while it's read
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                return false;
            };
            // comm may contain blanks and ')': the last ')' precedes the state
            let Some((_, fields)) = stat.rsplit_once(')') else {
                return false;
            };
            let mut fields = fields.split_ascii_whitespace();
            let state = fields.next();
            let process_group = fields
                .nth(1)
                .and_then(|group| group.parse::<libc::pid_t>().ok());
            process_group == Some(group) && !matches!(state, Some("Z" | "X"))
        })
    }

    pub fn spawn(
        cmd: &str,
        working_dir: &str,
        env: &[(String, String)],
        output: Option<&File>,
        group: Option<&mut Group>,
    ) -> io::Result<Child> {
        let invalid = || io::Error::from(io::ErrorKind::InvalidInput);
        #[cfg(target_os = "linux")]
        let session_command = std::env::var_os("VIBESHINE_MACHINE_HOST").is_some();
        #[cfg(not(target_os = "linux"))]
        let session_command = false;
        let mut command = if session_command {
            if cmd.is_empty() {
                return Err(invalid());
            }
            #[cfg(target_os = "linux")]
            {
                session_command_of(cmd, env)
            }
            #[cfg(not(target_os = "linux"))]
            unreachable!()
        } else {
            let parts = super::split_unix(cmd)
                .filter(|parts| !parts.is_empty())
                .ok_or_else(invalid)?;
            let program = if parts[0].contains('/') {
                parts[0].clone().into()
            } else {
                super::search_path(&parts[0]).ok_or(io::ErrorKind::NotFound)?
            };
            let mut command = Command::new(program);
            command.args(&parts[1..]);
            if !working_dir.is_empty() {
                command.current_dir(working_dir);
            }
            command
        };
        command.env_clear();
        #[cfg(target_os = "linux")]
        {
            // Keep the SteamOS host's private VAAPI driver out of the apps
            let marked = std::env::var("VIBESHINE_PRIVATE_VAAPI").is_ok_and(|marker| marker == "1");
            let daemon_value = |name| std::env::var(name).ok();
            command.envs(
                env.iter()
                    .filter(|(name, value)| {
                        !marked
                            || !(name == "VIBESHINE_PRIVATE_VAAPI"
                                || (matches!(
                                    name.as_str(),
                                    "LIBVA_DRIVERS_PATH" | "LIBVA_DRIVER_NAME"
                                ) && daemon_value(name.as_str()).as_ref() == Some(value)))
                    })
                    .map(|(name, value)| (name, value)),
            );
        }
        #[cfg(not(target_os = "linux"))]
        command.envs(env.iter().map(|(name, value)| (name, value)));
        command.stdin(Stdio::null());
        match output {
            Some(file) => {
                command.stdout(file.try_clone()?).stderr(file.try_clone()?);
            }
            None => {
                command.stdout(Stdio::null()).stderr(Stdio::null());
            }
        }
        if group.is_some() {
            command.process_group(0);
        }
        reset_signal_mask(&mut command);
        let child = command.spawn()?;
        if let Some(group) = group {
            group.0 = child.id() as libc::pid_t;
        }
        Ok(Child {
            child,
            status: None,
            reaped: false,
        })
    }

    /// The machine host runs commands in the desktop session through its broker
    #[cfg(target_os = "linux")]
    fn session_command_of(cmd: &str, env: &[(String, String)]) -> Command {
        let get_value = |name: &str| {
            env.iter()
                .find(|(existing, _)| existing == name)
                .map_or("", |(_, value)| value.as_str())
        };
        let wayland_hdr_compatibility =
            get_value("SUNSHINE_CLIENT_HDR") == "true" && get_value("ENABLE_HDR_WSI") == "1";
        let mut command = Command::new("/usr/libexec/vibeshine/vibeshine-session-exec");
        // Direct Steam and managed Lutris launches are semantic: the broker resolves the
        // user's metadata itself. The broker matches other commands to the ones it authorized.
        if let Some(arguments) = crate::steam::get_session_launch_arguments(cmd) {
            command.args(arguments);
        } else if let Some(arguments) =
            crate::lutris::get_session_launch_arguments(cmd, wayland_hdr_compatibility)
        {
            command.args(arguments);
        } else {
            command.args([
                if wayland_hdr_compatibility {
                    "app-wayland-hdr"
                } else {
                    "app"
                },
                cmd,
            ]);
        }
        command
    }
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;
    use std::fs::File;
    use std::io;
    use std::os::windows::io::{AsRawHandle, OwnedHandle};
    use std::sync::Mutex;
    use std::time::Duration;

    use log::{debug, error, info, warn};
    use windows::Win32::Foundation::{
        ERROR_MORE_DATA, ERROR_NO_ASSOCIATION, GENERIC_ALL, GetLastError, HANDLE, HWND, LPARAM,
        WAIT_TIMEOUT, WPARAM,
    };
    use windows::Win32::Security::{TOKEN_DUPLICATE, TOKEN_QUERY};
    use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT,
        JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_BASIC_PROCESS_ID_LIST,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicAccountingInformation,
        JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation, QueryInformationJobObject,
        SetInformationJobObject, TerminateJobObject,
    };
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CLASSES_ROOT, HKEY_CURRENT_USER, RegCloseKey, RegOpenCurrentUser,
        RegOpenUserClassesRoot, RegOverridePredefKey,
    };
    use windows::Win32::System::Threading::{
        CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_CONSOLE, CREATE_NO_WINDOW,
        CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, CreateProcessW,
        DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
        GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList,
        LPPROC_THREAD_ATTRIBUTE_LIST, OpenProcessToken, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
        PROC_THREAD_ATTRIBUTE_JOB_LIST, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION,
        STARTF_USESHOWWINDOW, STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess,
        UpdateProcThreadAttribute, WaitForSingleObject,
    };
    use windows::Win32::UI::Shell::{
        ASSOCF_NOTRUNCATE, ASSOCSTR_COMMAND, AssocQueryStringW, PathFindExtensionW,
        PathFindOnPathW, PathIsURLW, URL_PART_SCHEME, UrlGetPartW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, SW_HIDE, SendNotifyMessageW, WM_CLOSE,
    };
    use windows::core::{BOOL, HRESULT, PCWSTR, PWSTR, w};

    use crate::win::{self, borrow, own};

    const STILL_ACTIVE: u32 = 259;

    pub struct Child {
        pub process: OwnedHandle,
        pub pid: u32,
    }

    impl Child {
        pub fn is_running(&mut self) -> bool {
            unsafe { WaitForSingleObject(borrow(&self.process), 0) == WAIT_TIMEOUT }
        }

        pub fn wait(&mut self) -> io::Result<i32> {
            unsafe { WaitForSingleObject(borrow(&self.process), INFINITE) };
            Ok(self.get_exit_code() as i32)
        }

        pub fn get_exit_code(&self) -> i64 {
            let mut code = STILL_ACTIVE;
            let _ = unsafe { GetExitCodeProcess(borrow(&self.process), &mut code) };
            i64::from(code)
        }

        pub fn get_pid(&self) -> u32 {
            self.pid
        }

        pub fn detach(self) {}

        /// False if it had to be terminated
        pub fn wait_or_terminate(&self, timeout: Duration) -> bool {
            let process = borrow(&self.process);
            let exited = unsafe { WaitForSingleObject(process, timeout.as_millis() as u32) };
            if exited == WAIT_TIMEOUT {
                let _ = unsafe { TerminateProcess(process, 1) };
                unsafe { WaitForSingleObject(process, INFINITE) };
            }
            exited != WAIT_TIMEOUT
        }
    }

    pub fn reap_detached() {}

    /// The job object holding the app's command and its children
    pub struct Group(Option<OwnedHandle>);

    impl Default for Group {
        fn default() -> Self {
            let job = unsafe { CreateJobObjectW(None, PCWSTR::null()) }
                .ok()
                .map(own);
            if let Some(job) = &job {
                set_limits(
                    job,
                    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK,
                );
            }
            Group(job)
        }
    }

    fn set_limits(job: &OwnedHandle, flags: JOB_OBJECT_LIMIT) {
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = flags;
        let _ = unsafe {
            SetInformationJobObject(
                borrow(job),
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                size_of_val(&info) as u32,
            )
        };
    }

    impl Group {
        pub fn add(&self, process: &OwnedHandle) {
            if let Some(job) = &self.0 {
                let _ = unsafe { AssignProcessToJobObject(borrow(job), borrow(process)) };
            }
        }

        pub fn get_pids(&self) -> Option<Vec<u32>> {
            let job = self.0.as_ref()?;
            let mut buffer = vec![0usize; 64];
            loop {
                let size = (buffer.len() * size_of::<usize>()) as u32;
                if unsafe {
                    QueryInformationJobObject(
                        Some(borrow(job)),
                        JobObjectBasicProcessIdList,
                        buffer.as_mut_ptr().cast(),
                        size,
                        None,
                    )
                }
                .is_ok()
                {
                    break;
                }
                if unsafe { GetLastError() } != ERROR_MORE_DATA {
                    return None;
                }
                buffer.resize(buffer.len() * 2, 0);
            }
            let list = unsafe { &*buffer.as_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>() };
            let ids = unsafe {
                std::slice::from_raw_parts(
                    list.ProcessIdList.as_ptr(),
                    list.NumberOfProcessIdsInList as usize,
                )
            };
            Some(ids.iter().map(|&id| id as u32).collect())
        }

        pub fn is_running(&self) -> bool {
            let Some(job) = &self.0 else {
                return false;
            };
            let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
            if unsafe {
                QueryInformationJobObject(
                    Some(borrow(job)),
                    JobObjectBasicAccountingInformation,
                    (&raw mut info).cast(),
                    size_of_val(&info) as u32,
                    None,
                )
            }
            .is_err()
            {
                error!(
                    "Failed to get job accounting info: {}",
                    unsafe { GetLastError() }.0
                );
                return false;
            }
            info.ActiveProcesses != 0
        }

        /// Asks the windows of the group's processes to close
        pub fn request_exit(&self) -> bool {
            let Some(pids) = self.get_pids() else {
                warn!(
                    "Failed to enumerate processes in group: {}",
                    unsafe { GetLastError() }.0
                );
                return false;
            };
            if pids.is_empty() {
                return true;
            }
            unsafe extern "system" fn close(window: HWND, context: LPARAM) -> BOOL {
                let (pids, requested) = unsafe { &mut *(context.0 as *mut (Vec<u32>, bool)) };
                let mut pid = 0;
                if unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) } != 0
                    && pids.contains(&pid)
                {
                    if unsafe { SendNotifyMessageW(window, WM_CLOSE, WPARAM(0), LPARAM(0)) }.is_ok()
                    {
                        debug!("Sent WM_CLOSE to PID: {pid}");
                        *requested = true;
                    } else {
                        warn!(
                            "Failed to send WM_CLOSE to PID [{pid}]: {}",
                            unsafe { GetLastError() }.0
                        );
                    }
                }
                true.into()
            }
            let mut context = (pids, false);
            let _ = unsafe { EnumWindows(Some(close), LPARAM((&raw mut context) as isize)) };
            context.1
        }

        pub fn terminate(&mut self) {
            if let Some(job) = self.0.take() {
                let _ = unsafe { TerminateJobObject(borrow(&job), 1) };
            }
        }

        /// Lets go of the group, ending its processes unless kept, for a new one
        pub fn reset(&mut self, keep_processes: bool) {
            if keep_processes && let Some(job) = &self.0 {
                set_limits(job, JOB_OBJECT_LIMIT_BREAKAWAY_OK);
            }
            *self = Group::default();
        }
    }

    fn to_wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    fn from_wide(text: &[u16]) -> String {
        let length = text.iter().position(|&c| c == 0).unwrap_or(text.len());
        String::from_utf16_lossy(&text[..length])
    }

    /// The token's environment over ours, with both PATHs
    fn merge_user_environment(env: &mut Vec<(String, String)>, token: HANDLE) -> bool {
        let mut block: *mut c_void = std::ptr::null_mut();
        if unsafe { CreateEnvironmentBlock(&mut block, Some(token), false) }.is_err() {
            return false;
        }
        let mut entry = block.cast::<u16>().cast_const();
        loop {
            let length = (0..).take_while(|&i| unsafe { *entry.add(i) } != 0).count();
            if length == 0 {
                break;
            }
            let text =
                String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(entry, length) });
            entry = unsafe { entry.add(length + 1) };
            let (name, value) = text.split_once('=').unwrap_or((&text, ""));
            match env
                .iter_mut()
                .find(|(existing, _)| existing.eq_ignore_ascii_case(name))
            {
                Some((existing, existing_value)) if existing.eq_ignore_ascii_case("PATH") => {
                    *existing_value = format!("{value};{existing_value}");
                }
                Some((_, existing_value)) => *existing_value = value.to_owned(),
                None => env.push((name.to_owned(), value.to_owned())),
            }
        }
        let _ = unsafe { DestroyEnvironmentBlock(block) };
        true
    }

    fn create_environment_block(env: &[(String, String)]) -> Vec<u16> {
        let mut block: Vec<u16> = env
            .iter()
            .flat_map(|(name, value)| {
                format!("{name}={value}")
                    .encode_utf16()
                    .chain([0])
                    .collect::<Vec<_>>()
            })
            .collect();
        block.push(0);
        block
    }

    /// Makes HKEY_CLASSES_ROOT and HKEY_CURRENT_USER the token's, ours again without one
    fn override_user_keys(token: Option<&OwnedHandle>) -> bool {
        let Some(token) = token else {
            let _ = unsafe { RegOverridePredefKey(HKEY_CLASSES_ROOT, None) };
            let _ = unsafe { RegOverridePredefKey(HKEY_CURRENT_USER, None) };
            return true;
        };
        let mut classes = HKEY::default();
        let error =
            unsafe { RegOpenUserClassesRoot(borrow(token), None, GENERIC_ALL.0, &mut classes) };
        if error.is_err() {
            error!("Failed to open classes root for target user: {}", error.0);
            return false;
        }
        let mut user = HKEY::default();
        // RegOpenCurrentUser takes the user we impersonate
        let opened = win::impersonate(token, || {
            let error = unsafe { RegOpenCurrentUser(GENERIC_ALL.0, &mut user) };
            if error.is_err() {
                error!("Failed to open user key for target user: {}", error.0);
            }
            error.is_ok()
        });
        let overridden = opened == Some(true) && {
            let error = unsafe { RegOverridePredefKey(HKEY_CLASSES_ROOT, Some(classes)) };
            if error.is_err() {
                error!("Failed to override HKEY_CLASSES_ROOT: {}", error.0);
                false
            } else {
                let error = unsafe { RegOverridePredefKey(HKEY_CURRENT_USER, Some(user)) };
                if error.is_err() {
                    error!("Failed to override HKEY_CURRENT_USER: {}", error.0);
                    let _ = unsafe { RegOverridePredefKey(HKEY_CLASSES_ROOT, None) };
                }
                error.is_ok()
            }
        };
        let _ = unsafe { RegCloseKey(classes) };
        if opened == Some(true) {
            let _ = unsafe { RegCloseKey(user) };
        }
        overridden
    }

    /// Quotes an argument for CreateProcess
    fn escape_argument(argument: &str) -> String {
        if !argument.contains([' ', '\t', '\n', '\u{b}', '"']) {
            return argument.to_owned();
        }
        let mut escaped = String::from('"');
        let mut backslashes = 0;
        for c in argument.chars() {
            if c == '\\' {
                backslashes += 1;
                continue;
            }
            let count = if c == '"' {
                backslashes * 2 + 1
            } else {
                backslashes
            };
            escaped.extend(std::iter::repeat_n('\\', count));
            escaped.push(c);
            backslashes = 0;
        }
        escaped.extend(std::iter::repeat_n('\\', backslashes * 2));
        escaped.push('"');
        escaped
    }

    /// Turns URLs and documents into a command like ShellExecute would run
    fn resolve_command(
        cmd: &str,
        working_dir: &str,
        token: Option<&OwnedHandle>,
        flags: &mut PROCESS_CREATION_FLAGS,
    ) -> String {
        let parts = super::split_winmain(cmd);
        let Some(target) = parts.first() else {
            warn!("Failed to split command string: {cmd}");
            return cmd.to_owned();
        };
        let target_wide = to_wide(target);
        let lookup = if unsafe { PathIsURLW(PCWSTR(target_wide.as_ptr())) }.as_bool() {
            let mut scheme = [0u16; 128];
            let mut length = scheme.len() as u32;
            let result = unsafe {
                UrlGetPartW(
                    PCWSTR(target_wide.as_ptr()),
                    PWSTR(scheme.as_mut_ptr()),
                    &mut length,
                    URL_PART_SCHEME.0 as u32,
                    0,
                )
            };
            if let Err(e) = result {
                warn!(
                    "Failed to extract URL scheme from URL: {target} [{:#010x}]",
                    e.code().0
                );
                return cmd.to_owned();
            }
            from_wide(&scheme)
        } else {
            let extension = unsafe { PathFindExtensionW(PCWSTR(target_wide.as_ptr())) };
            let extension = if extension.is_null() {
                String::new()
            } else {
                unsafe { extension.to_string() }.unwrap_or_default()
            };
            // An .exe bypasses the resolution: its arguments are escaped as they always were
            if extension.is_empty() || extension.eq_ignore_ascii_case(".exe") {
                return cmd.to_owned();
            }
            extension
        };

        let mut command = [0u16; 260];
        let mut trampoline = false;
        let result = {
            // Overriding the predefined keys affects the whole process
            static PER_USER_KEYS: Mutex<()> = Mutex::new(());
            let _lock = PER_USER_KEYS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !override_user_keys(token) {
                return cmd.to_owned();
            }
            let lookup = to_wide(&lookup);
            let mut length = command.len() as u32;
            let mut result = unsafe {
                AssocQueryStringW(
                    ASSOCF_NOTRUNCATE,
                    ASSOCSTR_COMMAND,
                    PCWSTR(lookup.as_ptr()),
                    w!("open"),
                    Some(PWSTR(command.as_mut_ptr())),
                    &mut length,
                )
            };
            // UWP apps may have no command: start them through cmd, without job tracking (which
            // never worked for them) or a console window
            if result == HRESULT::from_win32(ERROR_NO_ASSOCIATION.0) {
                warn!("Using trampoline to handle target: {cmd}");
                let trampoline_command: Vec<u16> = "cmd.exe /c start \"\" /wait \"%1\" %*"
                    .encode_utf16()
                    .chain([0])
                    .collect();
                command[..trampoline_command.len()].copy_from_slice(&trampoline_command);
                trampoline = true;
                *flags &= !CREATE_NEW_CONSOLE;
                *flags |= CREATE_NO_WINDOW;
                result = HRESULT(0);
            }
            override_user_keys(None);
            result
        };
        if result.is_err() {
            warn!(
                "Failed to query command string for raw command: {cmd} [{:#010x}]",
                result.0
            );
            return cmd.to_owned();
        }

        // The common substitutions: %*, %0-%9, %L, %D, %V, %W
        let template = from_wide(&command);
        let mut resolved = String::new();
        let mut chars = template.chars();
        while let Some(c) = chars.next() {
            if c != '%' {
                resolved.push(c);
                continue;
            }
            let Some(next) = chars.next() else {
                break;
            };
            match next.to_ascii_lowercase() {
                '%' => resolved.push('%'),
                digit @ '0'..='9' => {
                    let index = (digit as usize - '0' as usize).saturating_sub(1);
                    if let Some(part) = parts.get(index) {
                        resolved.push_str(part);
                    }
                }
                '*' => {
                    let arguments: Vec<String> = parts[1..]
                        .iter()
                        .map(|argument| {
                            let escaped = escape_argument(argument);
                            if trampoline {
                                escape_for_cmd(&escaped)
                            } else {
                                escaped
                            }
                        })
                        .collect();
                    resolved.push_str(&arguments.join(" "));
                }
                'l' | 'd' | 'v' => {
                    let mut path = [0u16; 260];
                    let wide = to_wide(target);
                    if wide.len() > path.len() {
                        resolved.push_str(target);
                    } else {
                        path[..wide.len()].copy_from_slice(&wide);
                        let directory = to_wide(working_dir);
                        let others = [directory.as_ptr(), std::ptr::null()];
                        if unsafe { PathFindOnPathW(&mut path, Some(others.as_ptr())) }.as_bool() {
                            resolved.push_str(&from_wide(&path));
                        } else {
                            resolved.push_str(target);
                        }
                    }
                }
                'w' => resolved.push_str(working_dir),
                other => warn!("Unsupported argument replacement: %{other}"),
            }
        }
        info!("Resolved user-provided command '{cmd}' to '{resolved}'");
        resolved
    }

    fn escape_for_cmd(argument: &str) -> String {
        let mut escaped = String::new();
        for c in argument.chars() {
            if "()%!^\"<>&|".contains(c) {
                escaped.push('^');
            }
            escaped.push(c);
        }
        escaped
    }

    /// Runs the command as the console user when we're SYSTEM, in a new console or none
    pub fn spawn(
        cmd: &str,
        working_dir: &str,
        env: &[(String, String)],
        elevated: bool,
        console: bool,
        output: Option<&File>,
        group: Option<&mut Group>,
    ) -> io::Result<Child> {
        let child = spawn_with(
            cmd,
            working_dir,
            env,
            elevated,
            console,
            output,
            group,
            Kind::App,
        )?;
        info!("{cmd} running with PID {}", child.pid);
        Ok(child)
    }

    /// Runs the program as the console user with only its stdout in the file
    pub fn spawn_captured(cmd: &str, output: &File) -> io::Result<Child> {
        spawn_with(
            cmd,
            "",
            &crate::launcher::get_environment(),
            false,
            false,
            Some(output),
            None,
            Kind::Captured,
        )
    }

    /// Runs the program as the elevated console user with its window hidden
    pub fn spawn_hidden(cmd: &str, working_dir: &str) -> io::Result<Child> {
        spawn_with(
            cmd,
            working_dir,
            &crate::launcher::get_environment(),
            true,
            false,
            None,
            None,
            Kind::Hidden,
        )
    }

    #[derive(PartialEq)]
    enum Kind {
        App,
        Hidden,
        Captured,
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_with(
        cmd: &str,
        working_dir: &str,
        env: &[(String, String)],
        elevated: bool,
        console: bool,
        output: Option<&File>,
        group: Option<&mut Group>,
        kind: Kind,
    ) -> io::Result<Child> {
        let mut size = 0;
        let _ = unsafe { InitializeProcThreadAttributeList(None, 2, None, &mut size) };
        let mut list_buffer = vec![0u8; size];
        let list = LPPROC_THREAD_ATTRIBUTE_LIST(list_buffer.as_mut_ptr().cast());
        if unsafe { InitializeProcThreadAttributeList(Some(list), 2, None, &mut size) }.is_err() {
            return Err(io::ErrorKind::OutOfMemory.into());
        }
        struct List(LPPROC_THREAD_ATTRIBUTE_LIST);
        impl Drop for List {
            fn drop(&mut self) {
                unsafe { DeleteProcThreadAttributeList(self.0) };
            }
        }
        let _list = List(list);
        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.lpAttributeList = list;
        if kind == Kind::Hidden {
            startup.StartupInfo.dwFlags |= STARTF_USESHOWWINDOW;
            startup.StartupInfo.wShowWindow = SW_HIDE.0 as u16;
        }
        if let Some(file) = output {
            let handle = HANDLE(file.as_raw_handle());
            startup.StartupInfo.dwFlags |= STARTF_USESTDHANDLES;
            startup.StartupInfo.hStdOutput = handle;
            if kind != Kind::Captured {
                startup.StartupInfo.hStdError = handle;
            }
            // Passes only the log file, not all our inheritable handles
            let _ = unsafe {
                UpdateProcThreadAttribute(
                    list,
                    0,
                    PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                    Some((&raw const startup.StartupInfo.hStdOutput).cast()),
                    size_of::<HANDLE>(),
                    None,
                    None,
                )
            };
        }
        let job = group.and_then(|group| group.0.as_ref()).map(borrow);
        if let Some(job) = &job {
            let _ = unsafe {
                UpdateProcThreadAttribute(
                    list,
                    0,
                    PROC_THREAD_ATTRIBUTE_JOB_LIST as usize,
                    Some((job as *const HANDLE).cast()),
                    size_of::<HANDLE>(),
                    None,
                    None,
                )
            };
        }
        let inherit = output.is_some();
        let mut flags = EXTENDED_STARTUPINFO_PRESENT
            | CREATE_UNICODE_ENVIRONMENT
            | CREATE_BREAKAWAY_FROM_JOB
            | if console {
                CREATE_NEW_CONSOLE
            } else {
                CREATE_NO_WINDOW
            };
        let directory = to_wide(working_dir);
        let directory = if working_dir.is_empty() {
            PCWSTR::null()
        } else {
            PCWSTR(directory.as_ptr())
        };
        let mut env = env.to_vec();
        let mut info = PROCESS_INFORMATION::default();
        let launched = if win::is_running_as_system() {
            let token = if elevated {
                win::get_elevated_user_token()
            } else {
                win::get_user_token(true)
            };
            // Never launch with our own permissions instead
            let token = token.ok_or(io::ErrorKind::PermissionDenied)?;
            if !merge_user_environment(&mut env, borrow(&token)) {
                return Err(io::ErrorKind::OutOfMemory.into());
            }
            // Access checks, network shares and mapped drives are the user's
            win::impersonate(&token, || {
                let block = create_environment_block(&env);
                let mut command =
                    to_wide(&resolve_command(cmd, working_dir, Some(&token), &mut flags));
                unsafe {
                    CreateProcessAsUserW(
                        Some(borrow(&token)),
                        PCWSTR::null(),
                        Some(PWSTR(command.as_mut_ptr())),
                        None,
                        None,
                        inherit,
                        flags,
                        Some(block.as_ptr().cast()),
                        directory,
                        &startup.StartupInfo,
                        &mut info,
                    )
                }
                .is_ok()
            })
            .ok_or(io::ErrorKind::PermissionDenied)?
        } else {
            let mut token = HANDLE::default();
            if unsafe {
                OpenProcessToken(
                    GetCurrentProcess(),
                    TOKEN_QUERY | TOKEN_DUPLICATE,
                    &mut token,
                )
            }
            .is_err()
            {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            let token = own(token);
            if !merge_user_environment(&mut env, borrow(&token)) {
                return Err(io::ErrorKind::OutOfMemory.into());
            }
            let block = create_environment_block(&env);
            let mut command = to_wide(&resolve_command(cmd, working_dir, None, &mut flags));
            unsafe {
                CreateProcessW(
                    PCWSTR::null(),
                    Some(PWSTR(command.as_mut_ptr())),
                    None,
                    None,
                    inherit,
                    flags,
                    Some(block.as_ptr().cast()),
                    directory,
                    &startup.StartupInfo,
                    &mut info,
                )
            }
            .is_ok()
        };
        if !launched {
            error!("Failed to launch process: {}", unsafe { GetLastError() }.0);
            return Err(io::ErrorKind::InvalidInput.into());
        }
        drop(own(info.hThread));
        Ok(Child {
            process: own(info.hProcess),
            pid: info.dwProcessId,
        })
    }
}
