#![cfg(target_os = "linux")]

use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::Command;

use nix::sys::signal::{SigSet, Signal, raise};

#[test]
fn a_signal_that_the_host_blocks_still_ends_the_client() {
    for signal in [Signal::SIGTERM, Signal::SIGINT, Signal::SIGHUP] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_vibeshine-session-exec"));
        command.arg("display-query");
        // SAFETY: only makes system calls
        unsafe {
            command.pre_exec(move || {
                SigSet::from_iter([signal]).thread_block()?;
                Ok(raise(signal)?)
            })
        };
        let status = command.status().unwrap();
        assert_eq!(status.signal(), Some(signal as i32));
    }
}
