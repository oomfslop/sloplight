//! The SunshineService Windows service: keeps Sunshine.exe running as SYSTEM in the console session
use std::{
    env,
    ffi::c_void,
    path::{Path, PathBuf},
    process,
    ptr::null_mut,
    sync::OnceLock,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{
            ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_CALL_NOT_IMPLEMENTED,
            ERROR_FILE_EXISTS, ERROR_PROCESS_ABORTED, ERROR_SHUTDOWN_IN_PROGRESS, GENERIC_WRITE,
            HANDLE, HLOCAL, LocalFree, NO_ERROR, WAIT_EVENT, WAIT_OBJECT_0, WIN32_ERROR,
        },
        Security::{
            ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
                SDDL_REVISION_1, SE_FILE_OBJECT,
            },
            CONTAINER_INHERIT_ACE, CreateWellKnownSid, DACL_SECURITY_INFORMATION, DuplicateTokenEx,
            EqualSid, GetAce, GetAclInformation, GetSecurityDescriptorControl, IsValidAcl,
            OBJECT_INHERIT_ACE, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
            SE_DACL_PROTECTED, SECURITY_ATTRIBUTES, SECURITY_MAX_SID_SIZE, SecurityImpersonation,
            SetTokenInformation, TOKEN_ALL_ACCESS, TOKEN_DUPLICATE, TokenPrimary, TokenSessionId,
            WELL_KNOWN_SID_TYPE, WinBuiltinAdministratorsSid, WinLocalSystemSid,
        },
        Storage::FileSystem::{
            CREATE_NEW, CreateDirectoryW, CreateFileW, DeleteFileW, FILE_ALL_ACCESS,
            FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
            FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileAttributeTagInfo,
            GetFileAttributesW, GetFileInformationByHandleEx, INVALID_FILE_ATTRIBUTES,
            MOVEFILE_WRITE_THROUGH, MoveFileExW, OPEN_EXISTING, READ_CONTROL,
        },
        System::{
            Console::{
                AttachConsole, CTRL_C_EVENT, GenerateConsoleCtrlEvent, SetConsoleCtrlHandler,
            },
            JobObjects::{
                CreateJobObjectW, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
                JobObjectExtendedLimitInformation, SetInformationJobObject,
            },
            RemoteDesktop::WTSGetActiveConsoleSessionId,
            Services::{
                RegisterServiceCtrlHandlerExW, SERVICE_ACCEPT_PRESHUTDOWN,
                SERVICE_ACCEPT_SESSIONCHANGE, SERVICE_ACCEPT_STOP, SERVICE_CONTROL_INTERROGATE,
                SERVICE_CONTROL_PRESHUTDOWN, SERVICE_CONTROL_SESSIONCHANGE, SERVICE_CONTROL_STOP,
                SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS,
                SERVICE_STATUS_CURRENT_STATE, SERVICE_STATUS_HANDLE, SERVICE_STOP_PENDING,
                SERVICE_STOPPED, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS, SetServiceStatus,
                StartServiceCtrlDispatcherW,
            },
            Threading::{
                CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateEventW, CreateProcessAsUserW,
                DETACHED_PROCESS, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
                GetCurrentProcess, GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList,
                LPPROC_THREAD_ATTRIBUTE_LIST, OpenProcessToken, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                PROC_THREAD_ATTRIBUTE_JOB_LIST, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION,
                STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW, SetEvent, TerminateProcess,
                UpdateProcThreadAttribute, WaitForMultipleObjects, WaitForSingleObject,
            },
        },
        UI::{
            Shell::{FOLDERID_ProgramData, KF_FLAG_DEFAULT, SHGetKnownFolderPath},
            WindowsAndMessaging::WTS_CONSOLE_CONNECT,
        },
    },
    core::{Error, HRESULT, HSTRING, Owned, PCWSTR, PWSTR, Result, w},
};

const FAST_EXIT_WINDOW: Duration = Duration::from_secs(60);
const CRASH_LOOP_RESTART_DELAY_MS: u32 = 30_000;
const CRASH_LOOP_FAST_EXIT_THRESHOLD: u32 = 3;

struct Service {
    status: OnceLock<usize>,
    stop: HANDLE,
    session_change: HANDLE,
}

pub fn run() -> Result<i32> {
    let args: Vec<String> = env::args().collect();
    // A reinvocation of ourselves in the user session, to send Ctrl-C to Sunshine.exe
    if let [_, flag, pid] = args.as_slice()
        && flag == "--terminate"
    {
        return Ok(pid.parse().map_or(1, |pid| {
            send_ctrl_c(pid).map_or_else(
                |e| WIN32_ERROR::from_error(&e).map_or(1, |e| e.0 as i32),
                |_| 0,
            )
        }));
    }
    // Services start in System32. Sunshine.exe is in the parent of our folder.
    if let Some(dir) = env::current_exe()?.ancestors().nth(2) {
        env::set_current_dir(dir)?;
    }
    let services = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(w!("SunshineService").as_ptr().cast_mut()),
            lpServiceProc: Some(run_service),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    unsafe { StartServiceCtrlDispatcherW(services.as_ptr())? };
    Ok(0)
}

fn send_ctrl_c(pid: u32) -> Result<()> {
    unsafe {
        AttachConsole(pid)?;
        _ = SetConsoleCtrlHandler(None, true);
        GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0)
    }
}

impl Service {
    fn report(&self, state: SERVICE_STATUS_CURRENT_STATE, error: WIN32_ERROR) {
        let Some(&handle) = self.status.get() else {
            return;
        };
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: if state == SERVICE_RUNNING {
                SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_PRESHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE
            } else {
                0
            },
            dwWin32ExitCode: error.0,
            dwWaitHint: if state == SERVICE_STOP_PENDING {
                30_000
            } else {
                0
            },
            ..Default::default()
        };
        _ = unsafe { SetServiceStatus(SERVICE_STATUS_HANDLE(handle as _), &status) };
    }
}

unsafe extern "system" fn handle_control(
    control: u32,
    event: u32,
    _: *mut c_void,
    context: *mut c_void,
) -> u32 {
    let service = unsafe { &*context.cast::<Service>() };
    match control {
        SERVICE_CONTROL_INTERROGATE => {}
        SERVICE_CONTROL_SESSIONCHANGE => {
            // Sunshine has to move to the new console session
            if event == WTS_CONSOLE_CONNECT {
                _ = unsafe { SetEvent(service.session_change) };
            }
        }
        SERVICE_CONTROL_PRESHUTDOWN | SERVICE_CONTROL_STOP => {
            service.report(SERVICE_STOP_PENDING, NO_ERROR);
            _ = unsafe { SetEvent(service.stop) };
        }
        _ => return ERROR_CALL_NOT_IMPLEMENTED.0,
    }
    NO_ERROR.0
}

unsafe extern "system" fn run_service(_: u32, _: *mut PWSTR) {
    unsafe {
        let (stop, session_change) = (
            CreateEventW(None, true, false, None),
            CreateEventW(None, false, false, None),
        );
        // The handler stays registered until the process exits, so its context is never freed
        let service: &Service = Box::leak(Box::new(Service {
            status: OnceLock::new(),
            stop: stop.clone().unwrap_or_default(),
            session_change: session_change.clone().unwrap_or_default(),
        }));
        match RegisterServiceCtrlHandlerExW(
            w!("SunshineService"),
            Some(handle_control),
            Some(&raw const *service as _),
        ) {
            Ok(handle) => _ = service.status.set(handle.0 as usize),
            Err(e) => process::exit(e.code().0),
        }
        service.report(SERVICE_START_PENDING, NO_ERROR);
        if let Err(e) = stop.and(session_change) {
            return service.report(
                SERVICE_STOPPED,
                WIN32_ERROR::from_error(&e).unwrap_or(NO_ERROR),
            );
        }
        let log = open_log();
        service.report(SERVICE_RUNNING, NO_ERROR);
        env::set_var("SUNSHINE_LAUNCHED_BY_SERVICE", "1");
        keep_sunshine_running(service, log.as_deref().copied());
        // The service manager may start a replacement as soon as we report that we stopped,
        // and the log can't be opened twice
        drop(log);
        service.report(SERVICE_STOPPED, NO_ERROR);
    }
}

unsafe fn keep_sunshine_running(service: &Service, log: Option<HANDLE>) {
    let mut fast_exits = 0;
    let mut first_fast_exit = None;
    unsafe {
        while WaitForSingleObject(service.stop, 3000) != WAIT_OBJECT_0 {
            let session = WTSGetActiveConsoleSessionId();
            if session == u32::MAX {
                continue;
            }
            let Ok(token) = duplicate_token_for_session(session) else {
                continue;
            };
            // A job can't span sessions, so every process gets its own
            let Ok(job) = create_job() else { continue };
            let Ok(sunshine) = start_sunshine(*token, *job, log) else {
                continue;
            };
            let started = Instant::now();
            let exited_itself = wait_for_exit(service, session, *token, &sunshine);
            drop((sunshine, token, job));

            if !exited_itself || started.elapsed() > FAST_EXIT_WINDOW {
                fast_exits = 0;
                first_fast_exit = None;
                continue;
            }
            match first_fast_exit {
                Some(first) if Instant::now() - first <= FAST_EXIT_WINDOW => fast_exits += 1,
                _ => {
                    first_fast_exit = Some(Instant::now());
                    fast_exits = 1;
                }
            }
            if fast_exits >= CRASH_LOOP_FAST_EXIT_THRESHOLD
                && WaitForSingleObject(service.stop, CRASH_LOOP_RESTART_DELAY_MS) == WAIT_OBJECT_0
            {
                break;
            }
        }
    }
}

struct Process {
    handle: Owned<HANDLE>,
    id: u32,
}

/// Whether Sunshine exited itself, or else was stopped: the service stops or the console session changed
unsafe fn wait_for_exit(
    service: &Service,
    session: u32,
    token: HANDLE,
    sunshine: &Process,
) -> bool {
    const SUNSHINE_EXITED: WAIT_EVENT = WAIT_EVENT(WAIT_OBJECT_0.0 + 1);
    const SESSION_CHANGED: WAIT_EVENT = WAIT_EVENT(WAIT_OBJECT_0.0 + 2);
    unsafe {
        loop {
            match WaitForMultipleObjects(
                &[service.stop, *sunshine.handle, service.session_change],
                false,
                INFINITE,
            ) {
                SESSION_CHANGED if WTSGetActiveConsoleSessionId() == session => {}
                SUNSHINE_EXITED => {
                    let mut code = 0;
                    if GetExitCodeProcess(*sunshine.handle, &mut code).is_ok()
                        && code == ERROR_SHUTDOWN_IN_PROGRESS.0
                    {
                        // Sunshine asks us to stop as well
                        _ = SetEvent(service.stop);
                    }
                    return true;
                }
                _ => {
                    stop_sunshine(token, sunshine);
                    return false;
                }
            }
        }
    }
}

unsafe fn stop_sunshine(token: HANDLE, sunshine: &Process) {
    unsafe {
        if request_exit(token, sunshine.id)
            && WaitForSingleObject(*sunshine.handle, 20_000) == WAIT_OBJECT_0
        {
            return;
        }
        // Termination fails when the process has exited already. Otherwise fail the service instead of
        // waiting forever: our exit closes the job, which kills the process as a last resort.
        if let Err(e) = TerminateProcess(*sunshine.handle, ERROR_PROCESS_ABORTED.0)
            && WaitForSingleObject(*sunshine.handle, 0) != WAIT_OBJECT_0
        {
            process::exit(e.code().0);
        }
        // Termination is asynchronous, and the process holds the log until it completes
        if WaitForSingleObject(*sunshine.handle, INFINITE) != WAIT_OBJECT_0 {
            process::exit(Error::from_thread().code().0);
        }
    }
}

/// Runs ourselves in the user session, where we can attach to Sunshine's console and send it Ctrl-C
unsafe fn request_exit(token: HANDLE, pid: u32) -> bool {
    let Ok(exe) = env::current_exe() else {
        return false;
    };
    let mut command: Vec<u16> = format!("\"{}\" --terminate {pid}\0", exe.display())
        .encode_utf16()
        .collect();
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        lpDesktop: get_desktop_name(),
        ..Default::default()
    };
    unsafe {
        let Ok(helper) = create_process(
            token,
            &HSTRING::from(exe.as_path()),
            Some(PWSTR(command.as_mut_ptr())),
            false,
            DETACHED_PROCESS,
            &startup,
        ) else {
            return false;
        };
        WaitForSingleObject(*helper.handle, INFINITE);
        let mut code = 1;
        GetExitCodeProcess(*helper.handle, &mut code).is_ok() && code == 0
    }
}

unsafe fn start_sunshine(token: HANDLE, job: HANDLE, log: Option<HANDLE>) -> Result<Process> {
    unsafe {
        let mut size = 0;
        _ = InitializeProcThreadAttributeList(None, 2, None, &mut size);
        let mut buffer = vec![0usize; size.div_ceil(size_of::<usize>())];
        let attributes = LPPROC_THREAD_ATTRIBUTE_LIST(buffer.as_mut_ptr().cast());
        InitializeProcThreadAttributeList(Some(attributes), 2, None, &mut size)?;

        let mut startup = STARTUPINFOEXW {
            lpAttributeList: attributes,
            ..Default::default()
        };
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.StartupInfo.lpDesktop = get_desktop_name();
        let set_attribute = |attribute: u32, handle: &HANDLE| {
            UpdateProcThreadAttribute(
                attributes,
                0,
                attribute as usize,
                Some(&raw const *handle as _),
                size_of::<HANDLE>(),
                None,
                None,
            )
        };
        let mut result = set_attribute(PROC_THREAD_ATTRIBUTE_JOB_LIST, &job);
        if let Some(log) = &log {
            startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            startup.StartupInfo.hStdOutput = *log;
            startup.StartupInfo.hStdError = *log;
            // The log is the only handle Sunshine may inherit
            result = result.and(set_attribute(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, log));
        }
        let process = result.and_then(|()| {
            create_process(
                token,
                &HSTRING::from("Sunshine.exe"),
                None,
                log.is_some(),
                CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT,
                &raw const startup as _,
            )
        });
        DeleteProcThreadAttributeList(attributes);
        process
    }
}

fn get_desktop_name() -> PWSTR {
    PWSTR(w!("winsta0\\default").as_ptr().cast_mut())
}

unsafe fn create_process(
    token: HANDLE,
    exe: &HSTRING,
    command: Option<PWSTR>,
    inherit_handles: bool,
    flags: PROCESS_CREATION_FLAGS,
    startup: *const STARTUPINFOW,
) -> Result<Process> {
    unsafe {
        let mut info = PROCESS_INFORMATION::default();
        let flags = CREATE_UNICODE_ENVIRONMENT | flags;
        CreateProcessAsUserW(
            Some(token),
            exe,
            command,
            None,
            None,
            inherit_handles,
            flags,
            None,
            None,
            startup,
            &mut info,
        )?;
        _ = Owned::new(info.hThread);
        Ok(Process {
            handle: Owned::new(info.hProcess),
            id: info.dwProcessId,
        })
    }
}

/// Our own SYSTEM token, moved to the session
unsafe fn duplicate_token_for_session(session: u32) -> Result<Owned<HANDLE>> {
    unsafe {
        let (mut current, mut token) = (HANDLE::default(), HANDLE::default());
        OpenProcessToken(GetCurrentProcess(), TOKEN_DUPLICATE, &mut current)?;
        let current = Owned::new(current);
        DuplicateTokenEx(
            *current,
            TOKEN_ALL_ACCESS,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut token,
        )?;
        let token = Owned::new(token);
        SetTokenInformation(
            *token,
            TokenSessionId,
            &raw const session as _,
            size_of::<u32>() as u32,
        )?;
        Ok(token)
    }
}

/// Sunshine dies with us, but what it launches may break away and live on, so a crash of ours
/// doesn't lose the user's data
unsafe fn create_job() -> Result<Owned<HANDLE>> {
    unsafe {
        let job = Owned::new(CreateJobObjectW(None, None)?);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags =
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        SetInformationJobObject(
            *job,
            JobObjectExtendedLimitInformation,
            &raw const limits as _,
            size_of_val(&limits) as u32,
        )?;
        Ok(job)
    }
}

/// A new log file that only SYSTEM and administrators can touch, or else NUL: the service runs
/// without a log rather than write through a folder someone else controls
unsafe fn open_log() -> Option<Owned<HANDLE>> {
    unsafe {
        create_log()
            .or_else(|_| {
                let security = SECURITY_ATTRIBUTES {
                    nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                    bInheritHandle: true.into(),
                    ..Default::default()
                };
                let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
                CreateFileW(
                    w!("\\\\.\\NUL"),
                    GENERIC_WRITE.0,
                    share,
                    Some(&security),
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    None,
                )
                .map(|handle| Owned::new(handle))
            })
            .ok()
    }
}

unsafe fn create_log() -> Result<Owned<HANDLE>> {
    unsafe {
        let root = SHGetKnownFolderPath(&FOLDERID_ProgramData, KF_FLAG_DEFAULT, None)?;
        let dir = PathBuf::from(String::from_utf16_lossy(root.as_wide())).join("Vibeshine");
        windows::Win32::System::Com::CoTaskMemFree(Some(root.0.cast()));
        secure_directory(&dir)?;
        let dir = dir.join("Logs");
        secure_directory(&dir)?;

        let descriptor = parse_security_descriptor(w!("O:SYG:SYD:P(A;;FA;;;SY)(A;;FA;;;BA)"))?;
        let security = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0.0,
            bInheritHandle: true.into(),
        };
        let create = |path: &Path| {
            let flags = FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT;
            CreateFileW(
                &HSTRING::from(path),
                GENERIC_WRITE.0,
                FILE_SHARE_READ,
                Some(&security),
                CREATE_NEW,
                flags,
                None,
            )
            .map(|handle| Owned::new(handle))
        };
        // An existing object is never opened: a folder or a junction there is left alone, and a log
        // someone holds open can't be deleted. Both end up with a fresh name in the secured folder.
        let path = dir.join("sunshine-service.log");
        let path_string = HSTRING::from(path.as_path());
        let attributes = GetFileAttributesW(&path_string);
        if attributes != INVALID_FILE_ATTRIBUTES
            && attributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT).0 == 0
        {
            _ = DeleteFileW(&path_string);
        }
        let nonce = get_nonce();
        create(&path).or_else(|e| {
            (0..32)
                .find_map(|i| create(&dir.join(format!("sunshine-service-{nonce}-{i}.log"))).ok())
                .ok_or(e)
        })
    }
}

fn get_nonce() -> String {
    format!("{}-{}", process::id(), unsafe {
        windows::Win32::System::SystemInformation::GetTickCount64()
    })
}

struct SecurityDescriptor(PSECURITY_DESCRIPTOR);

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

unsafe fn parse_security_descriptor(sddl: PCWSTR) -> Result<SecurityDescriptor> {
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl,
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )?
    };
    Ok(SecurityDescriptor(descriptor))
}

/// Creates the folder for SYSTEM and administrators only. One that others can change is moved
/// away instead of taken over: handles opened before a change of its DACL keep their access.
unsafe fn secure_directory(path: &Path) -> Result<()> {
    unsafe {
        let name = HSTRING::from(path);
        let descriptor =
            parse_security_descriptor(w!("O:SYG:SYD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"))?;
        let security = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0.0,
            ..Default::default()
        };
        for _ in 0..2 {
            let created = CreateDirectoryW(&name, Some(&security));
            if let Err(e) = &created
                && e.code() != ERROR_ALREADY_EXISTS.to_hresult()
            {
                return created;
            }
            if is_private_directory(&name)? {
                return Ok(());
            }
            if created.is_ok() {
                break;
            }
            quarantine(path)?;
        }
        Err(ERROR_ACCESS_DENIED.into())
    }
}

unsafe fn quarantine(path: &Path) -> Result<()> {
    let nonce = get_nonce();
    let mut result = Ok(());
    for i in 0..32 {
        let target = HSTRING::from(format!("{}.untrusted-{nonce}-{i}", path.display()));
        result = unsafe { MoveFileExW(&HSTRING::from(path), &target, MOVEFILE_WRITE_THROUGH) };
        let taken: [HRESULT; 2] = [
            ERROR_ALREADY_EXISTS.to_hresult(),
            ERROR_FILE_EXISTS.to_hresult(),
        ];
        if !result.as_ref().is_err_and(|e| taken.contains(&e.code())) {
            break;
        }
    }
    result
}

unsafe fn is_private_directory(name: &HSTRING) -> Result<bool> {
    unsafe {
        let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
        let flags = FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT;
        let directory = Owned::new(CreateFileW(
            name,
            READ_CONTROL.0,
            share,
            None,
            OPEN_EXISTING,
            flags,
            None,
        )?);
        let mut tag = FILE_ATTRIBUTE_TAG_INFO::default();
        GetFileInformationByHandleEx(
            *directory,
            FileAttributeTagInfo,
            &raw mut tag as _,
            size_of_val(&tag) as u32,
        )?;
        if tag.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Err(ERROR_ACCESS_DENIED.into());
        }

        let (mut owner, mut dacl, mut descriptor) = (
            PSID::default(),
            null_mut::<ACL>(),
            PSECURITY_DESCRIPTOR::default(),
        );
        GetSecurityInfo(
            *directory,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            Some(&mut dacl),
            None,
            Some(&mut descriptor),
        )
        .ok()?;
        let descriptor = SecurityDescriptor(descriptor);
        if owner.is_invalid() || dacl.is_null() {
            return Err(ERROR_ACCESS_DENIED.into());
        }

        let mut system = create_well_known_sid(WinLocalSystemSid)?;
        let mut administrators = create_well_known_sid(WinBuiltinAdministratorsSid)?;
        let trustees = [
            PSID(system.as_mut_ptr().cast()),
            PSID(administrators.as_mut_ptr().cast()),
        ];
        let (mut control, mut revision) = (0, 0);
        GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision)?;
        if !trustees.iter().any(|&sid| EqualSid(owner, sid).is_ok())
            || control & SE_DACL_PROTECTED.0 == 0
            || !IsValidAcl(dacl).as_bool()
        {
            return Ok(false);
        }

        let mut info = ACL_SIZE_INFORMATION::default();
        GetAclInformation(
            dacl,
            &raw mut info as _,
            size_of_val(&info) as u32,
            AclSizeInformation,
        )?;
        let mut has_full_access = [false; 2];
        for i in 0..info.AceCount {
            let mut ace = null_mut();
            GetAce(dacl, i, &mut ace)?;
            const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
            let inherited_by_all = (OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE).0 as u8;
            let header = &*ace.cast::<ACE_HEADER>();
            if header.AceType != ACCESS_ALLOWED_ACE_TYPE
                || header.AceFlags & inherited_by_all != inherited_by_all
            {
                return Ok(false);
            }
            let ace = ace.cast::<ACCESS_ALLOWED_ACE>();
            let sid = PSID((&raw mut (*ace).SidStart).cast());
            let Some(trustee) = trustees
                .iter()
                .position(|&trustee| EqualSid(sid, trustee).is_ok())
            else {
                return Ok(false);
            };
            if (*ace).Mask & FILE_ALL_ACCESS.0 != FILE_ALL_ACCESS.0 {
                return Ok(false);
            }
            has_full_access[trustee] = true;
        }
        Ok(has_full_access == [true; 2])
    }
}

unsafe fn create_well_known_sid(
    kind: WELL_KNOWN_SID_TYPE,
) -> Result<[u32; SECURITY_MAX_SID_SIZE as usize / 4]> {
    let mut sid = [0; SECURITY_MAX_SID_SIZE as usize / 4];
    let mut size = SECURITY_MAX_SID_SIZE;
    unsafe { CreateWellKnownSid(kind, None, Some(PSID(sid.as_mut_ptr().cast())), &mut size)? };
    Ok(sid)
}
