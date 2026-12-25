#![cfg(target_os = "linux")]

mod common;

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};

use common::Compositor;
use wayland_server::protocol::wl_output;

fn create_command(compositor: &Compositor) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_vibeshine-display-observer"));
    command.env("WAYLAND_DISPLAY", compositor.get_socket());
    command
}

#[test]
fn a_query_prints_the_power_state() {
    let compositor = Compositor::start();
    let output = create_command(&compositor).output().unwrap();
    assert_eq!(output.stdout, b"HDMI-A-1\t1\t0\n");
    assert!(output.status.success());
}

#[test]
fn only_real_changes_are_reported_after_ready() {
    let compositor = Compositor::start();
    let mut observer = create_command(&compositor)
        .arg("--watch")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(observer.stdout.take().unwrap()).lines();
    let mut read = || lines.next().unwrap().unwrap();
    assert_eq!(read(), "S\tHDMI-A-1\t1\t0");
    assert_eq!(read(), "READY");
    compositor.change(|outputs| {
        let output = &outputs.outputs[0];
        output.mode(wl_output::Mode::Current, 3840, 2160, 120000);
        output.mode(wl_output::Mode::empty(), 800, 600, 60000);
        output.done();
        outputs.powers[0].mode(3);
        outputs.powers[0].done();
        output.mode(wl_output::Mode::Current, 1920, 1080, 60000);
        output.done();
        output.done();
        outputs.powers[0].mode(0);
        outputs.powers[0].done();
    });
    assert_eq!(read(), "S\tHDMI-A-1\t1\t3");
    assert_eq!(read(), "T\tHDMI-A-1");
    assert_eq!(read(), "S\tHDMI-A-1\t1\t0");
    compositor.remove_output();
    assert_eq!(read(), "T\tHDMI-A-1");
    drop(compositor);
    assert!(observer.wait().unwrap().success());
    assert!(lines.next().is_none());
}
