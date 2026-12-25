#![cfg(target_os = "linux")]

mod common;

use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::mpsc::{Sender, channel};
use std::time::Duration;

use common::Bus;

#[derive(Debug, PartialEq, Eq)]
enum Call {
    Add(&'static str, u32, String),
    Release(&'static str, u32),
}

struct PowerManager(&'static str, Sender<Call>);

#[zbus::interface(name = "org.kde.Solid.PowerManagement.PolicyAgent")]
impl PowerManager {
    fn add_inhibition(&self, policies: u32, _application: &str, reason: String) -> u32 {
        self.1.send(Call::Add(self.0, policies, reason)).unwrap();
        7
    }

    fn release_inhibition(&self, cookie: u32) {
        self.1.send(Call::Release(self.0, cookie)).unwrap();
    }
}

#[test]
fn a_retained_display_only_blocks_the_screen_until_the_helper_ends() {
    let bus = Bus::start();
    let (sender, calls) = channel();
    let start = |name| {
        let connection = bus.connect();
        connection
            .object_server()
            .at(
                "/org/kde/Solid/PowerManagement/PolicyAgent",
                PowerManager(name, sender.clone()),
            )
            .unwrap();
        connection
            .request_name_with_flags(
                "org.kde.Solid.PowerManagement.PolicyAgent",
                zbus::fdo::RequestNameFlags::AllowReplacement
                    | zbus::fdo::RequestNameFlags::ReplaceExisting,
            )
            .unwrap();
        connection
    };
    let receive = || calls.recv_timeout(Duration::from_secs(5)).unwrap();
    let screen = || "Retained remote display".to_owned();
    let _first = start("first");

    let mut command = Command::new(env!("CARGO_BIN_EXE_vibeshine-display-power"));
    command
        .arg("retain")
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .env("DBUS_SYSTEM_BUS_ADDRESS", &bus.address)
        .stdout(Stdio::piped());
    // SAFETY: only makes system calls
    unsafe { command.pre_exec(|| Ok(rustix::thread::set_no_new_privs(true)?)) };
    let mut helper = command.spawn().unwrap();
    let mut token = [0];
    helper
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut token)
        .unwrap();
    assert_eq!(token, *b"R");
    assert_eq!(receive(), Call::Add("first", 4, screen()));

    // A restarted PowerDevil has to be asked again
    let _second = start("second");
    assert_eq!(receive(), Call::Add("second", 4, screen()));
    assert_eq!(receive(), Call::Release("first", 7));

    // SAFETY: the helper isn't reaped yet
    unsafe { libc::kill(helper.id() as i32, libc::SIGTERM) };
    assert!(helper.wait().unwrap().success());
    assert_eq!(receive(), Call::Release("second", 7));
}
