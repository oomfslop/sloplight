//! Optional end-stream shortcut on the console user's desktop, reported to the server through its pipe
use std::{env, fs::OpenOptions, io::Write, os::windows::io::AsRawHandle};
use windows::{
    Win32::{
        Foundation::HANDLE,
        System::{
            Pipes::GetNamedPipeServerProcessId,
            RemoteDesktop::{ProcessIdToSessionId, WTSGetActiveConsoleSessionId},
            StationsAndDesktops::{
                DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, DESKTOP_WRITEOBJECTS,
                GetProcessWindowStation, GetUserObjectInformationW, OpenDesktopW, SetThreadDesktop,
                UOI_NAME,
            },
            Threading::GetCurrentProcessId,
        },
        UI::{
            Input::KeyboardAndMouse::{HOT_KEY_MODIFIERS, MOD_NOREPEAT, RegisterHotKey},
            WindowsAndMessaging::{GetMessageW, MSG, SetTimer, WM_HOTKEY, WM_TIMER},
        },
    },
    core::w,
};

#[repr(u8)]
#[derive(Clone, Copy)]
enum Message {
    Ready = 1,
    Terminate = 2,
    Heartbeat = 3,
    RegistrationFailed = 4,
}

pub fn run() -> windows::core::Result<i32> {
    let args: Vec<String> = env::args().skip(1).collect();
    let [pipe, host_pid, key, modifiers] = args.as_slice() else {
        return Ok(1);
    };
    let (Ok(host_pid @ 1..), Ok(key), Ok(modifiers @ 1..=0xF)) = (
        host_pid.parse::<u32>(),
        key.parse::<u8>(),
        modifiers.parse::<u32>(),
    ) else {
        return Ok(1);
    };
    // Letters, digits and F1 to F24
    if !matches!(key, b'A'..=b'Z' | b'0'..=b'9' | 0x70..=0x87) {
        return Ok(1);
    }
    unsafe {
        let mut session = 0;
        ProcessIdToSessionId(GetCurrentProcessId(), &mut session)?;
        if session == 0 || session != WTSGetActiveConsoleSessionId() {
            return Ok(2);
        }
        // Secure desktop input is intentionally outside this feature's contract.
        let mut station = [0u16; 256];
        let station_size = size_of_val(&station) as u32;
        if GetUserObjectInformationW(
            HANDLE(GetProcessWindowStation()?.0),
            UOI_NAME,
            Some(station.as_mut_ptr().cast()),
            station_size,
            None,
        )
        .is_err()
            || !String::from_utf16_lossy(&station)
                .trim_end_matches('\0')
                .eq_ignore_ascii_case("WinSta0")
        {
            return Ok(3);
        }
        let Ok(desktop) = OpenDesktopW(
            w!("Default"),
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_READOBJECTS.0 | DESKTOP_WRITEOBJECTS.0,
        ) else {
            return Ok(3);
        };
        if SetThreadDesktop(desktop).is_err() {
            return Ok(3);
        }
        let Ok(mut pipe) = OpenOptions::new().write(true).open(pipe) else {
            return Ok(4);
        };
        let mut server_pid = 0;
        if GetNamedPipeServerProcessId(HANDLE(pipe.as_raw_handle()), &mut server_pid).is_err()
            || server_pid != host_pid
        {
            return Ok(4);
        }
        let mut send = |message: Message| pipe.write_all(&[message as u8]).is_ok();

        if RegisterHotKey(
            None,
            1,
            HOT_KEY_MODIFIERS(modifiers) | MOD_NOREPEAT,
            key.into(),
        )
        .is_err()
        {
            send(Message::RegistrationFailed);
            return Ok(5);
        }
        let mut healthy = SetTimer(None, 0, 1000, None) != 0 && send(Message::Ready);
        let mut msg = MSG::default();
        while healthy && GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let message = match msg.message {
                WM_TIMER => Message::Heartbeat,
                WM_HOTKEY => Message::Terminate,
                _ => continue,
            };
            healthy = session == WTSGetActiveConsoleSessionId() && send(message);
        }
    }
    Ok(0)
}
