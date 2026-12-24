//! Maintenance commands of the native Linux packages, which run instead of the host

use std::ffi::{CStr, OsStr, c_char, c_int};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::process::Command;

const HELP: &str = "\
Linux maintenance (native packages):
  vibeshine paths                    Show settings and program locations
  vibeshine status                   Show machine service status
  sudo vibeshine logs                 Show recent service logs
  sudo vibeshine configure USER       Select the desktop owner and migrate settings
  sudo vibeshine migrate              Prepare existing settings after an upgrade
  sudo vibeshine authorize-commands   Approve commands in the application list
  sudo vibeshine driver install       Install/update the virtual-display driver
  sudo vibeshine driver status        Show virtual-display driver status
  sudo vibeshine reset                Erase settings and pairings; ends active streams
";

const PATHS: &str = "\
Native Linux package locations:
  Settings, credentials, pairings, apps: /var/lib/vibeshine
  Configuration file: /var/lib/vibeshine/vibeshine.conf
  Administrator policy: /etc/vibeshine
  Temporary session data: /run/vibeshine
  Programs: /usr/bin/vibeshine, /usr/libexec/vibeshine
  Assets: /usr/share/vibeshine
  Logs: sudo vibeshine logs
  Legacy user settings (imported once): ~/.config/vibeshine
";

/// The program and its arguments, fixed ones but for the user: no shell, PATH search, or
/// privilege escalation. Administrative helpers enforce their own UID check.
fn get_command<'a>(name: &'a str, arguments: &[&'a OsStr]) -> Option<Vec<&'a OsStr>> {
    const MACHINE_HOST: &str = "/usr/libexec/vibeshine/vibeshine-machine-host";
    Some(match (name, arguments) {
        ("configure", [user]) if !matches!(user.as_bytes().first(), None | Some(b'-')) => {
            vec![OsStr::new(MACHINE_HOST), OsStr::new("configure"), user]
        }
        ("migrate", []) => [MACHINE_HOST, "configure-auto"].map(OsStr::new).into(),
        ("authorize-commands" | "reset", []) => [MACHINE_HOST, name].map(OsStr::new).into(),
        ("driver", [action]) if *action == "install" || *action == "status" => {
            let installer = "/usr/libexec/vibeshine/vibeshine-drm-install";
            vec![OsStr::new(installer), action]
        }
        ("status", []) => [
            "/usr/bin/systemctl",
            "--no-pager",
            "--full",
            "status",
            "vibeshine-session-controller.service",
            "vibeshine-session-exec.socket",
            "vibeshine.service",
        ]
        .map(OsStr::new)
        .into(),
        ("logs", []) => [
            "/usr/bin/journalctl",
            "--no-pager",
            "-n",
            "200",
            "-u",
            "vibeshine-session-controller.service",
            "-u",
            "vibeshine-session-exec@.service",
            "-u",
            "vibeshine.service",
        ]
        .map(OsStr::new)
        .into(),
        _ => return None,
    })
}

/// Returns the exit code, None if the arguments are those of the host. A command with invalid
/// arguments must never start another host.
pub fn run(arguments: &[&OsStr]) -> Option<i32> {
    let (name, arguments) = arguments.split_first()?;
    let name = name.to_str()?;
    if !matches!(
        name,
        "configure"
            | "migrate"
            | "authorize-commands"
            | "reset"
            | "driver"
            | "status"
            | "logs"
            | "paths"
            | "maintenance-help"
    ) {
        return None;
    }
    if cfg!(feature = "steamos") {
        eprintln!(
            "Vibeshine: native Linux maintenance commands are unavailable in the SteamOS user bundle."
        );
        return Some(2);
    }
    if arguments.is_empty() {
        let text = match name {
            "paths" => PATHS,
            "maintenance-help" => HELP,
            _ => "",
        };
        if !text.is_empty() {
            print!("{text}");
            return Some(0);
        }
    }
    let Some(command) = get_command(name, arguments) else {
        eprint!("{HELP}");
        return Some(2);
    };
    let error = Command::new(command[0]).args(&command[1..]).exec();
    eprintln!(
        "Vibeshine: cannot execute {}: {error}",
        command[0].display()
    );
    Some(1)
}

/// Returns the exit code, -1 if the arguments are those of the host
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_linux_run_maintenance(argc: c_int, argv: *const *const c_char) -> c_int {
    let arguments: Vec<_> = (1..argc.max(1) as usize)
        .map(|index| OsStr::from_bytes(unsafe { CStr::from_ptr(*argv.add(index)) }.to_bytes()))
        .collect();
    run(&arguments).unwrap_or(-1)
}

#[unsafe(no_mangle)]
extern "C" fn rust_linux_print_maintenance_help() {
    if !cfg!(feature = "steamos") {
        println!("{HELP}");
    }
}
