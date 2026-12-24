//! The commands that the administrator has allowed, and where to run them

use std::ffi::{CStr, CString, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use rustix::fs::{Access, access};

use super::identity::{is_safe_text, read_protected_file, split_lines};

fn parse_first_shell_word(command: &[u8]) -> Option<Vec<u8>> {
    enum Quote {
        None,
        Single,
        Double,
    }
    if !is_safe_text(command, 65535, false) {
        return None;
    }
    let mut quote = Quote::None;
    let mut word = Vec::new();
    let mut characters = command.trim_ascii_start().iter().copied().peekable();
    while let Some(mut character) = characters.next() {
        match quote {
            Quote::None => match character {
                b' ' => break,
                b'\'' => {
                    quote = Quote::Single;
                    continue;
                }
                b'"' => {
                    quote = Quote::Double;
                    continue;
                }
                b'\\' => character = characters.next()?,
                _ => {}
            },
            Quote::Single => {
                if character == b'\'' {
                    quote = Quote::None;
                    continue;
                }
            }
            Quote::Double => {
                if character == b'"' {
                    quote = Quote::None;
                    continue;
                }
                if character == b'\\'
                    && let Some(escaped) = characters.next_if(|next| b"$`\"\\".contains(next))
                {
                    character = escaped;
                }
            }
        }
        word.push(character);
    }
    (matches!(quote, Quote::None) && (1..libc::PATH_MAX as usize).contains(&word.len()))
        .then_some(word)
}

fn get_executable_directory(command: &[u8]) -> Option<CString> {
    let executable = parse_first_shell_word(command)?;
    if executable.windows(3).any(|part| part == b"://") {
        return None;
    }
    let executable = Path::new(OsStr::from_bytes(&executable));
    let resolved = if executable.is_absolute() {
        executable.to_owned()
    } else {
        if executable.as_os_str().as_bytes().contains(&b'/') {
            return None;
        }
        ["/usr/local/bin", "/usr/bin", "/bin"]
            .iter()
            .map(|directory| Path::new(directory).join(executable))
            .find(|path| path.is_file() && access(path, Access::EXEC_OK).is_ok())?
    };
    let path = resolved.as_os_str().as_bytes();
    let separator = path.iter().rposition(|byte| *byte == b'/')?;
    CString::new(&path[..separator.max(1)]).ok()
}

/// The directory to run the command in, empty without a preference. None if it's not allowed.
pub fn authorize_command(role: &CStr, command: &[u8], service_gid: u32) -> Option<CString> {
    if !is_safe_text(command, 65535, false) {
        return None;
    }
    let manifest =
        read_protected_file("/etc/vibeshine/session-commands", service_gid, 1048576).ok()?;
    let directory = find_command(&manifest, role.to_bytes(), command)?;
    if directory.is_empty() {
        return Some(get_executable_directory(command).unwrap_or_default());
    }
    Some(directory)
}

fn find_command(manifest: &[u8], role: &[u8], command: &[u8]) -> Option<CString> {
    let mut lines = split_lines(manifest);
    if lines.next()? != b"# vibeshine-session-commands-v2" {
        return None;
    }
    let mut found = None;
    for line in lines {
        let mut fields = line.splitn(3, |byte| *byte == b'\t');
        let (Some(line_role), Some(directory), Some(line_command)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if !is_safe_text(directory, libc::PATH_MAX as usize - 1, true)
            || !(directory.is_empty() || directory.starts_with(b"/"))
        {
            return None;
        }
        if line_role == role && line_command == command {
            if found.is_some() {
                return None;
            }
            found = CString::new(directory).ok();
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_commands_of_the_manifest_run() {
        let manifest = b"# vibeshine-session-commands-v2\n\
            comment\n\
            desktop\t/opt/game\tgame --flag\n\
            desktop\t\tother\n\
            desktop\t\ttwice\n\
            desktop\t/opt\ttwice\n\
            greeter\t\tgreeter-only\n";
        let find = |command: &[u8]| find_command(manifest, b"desktop", command);
        assert_eq!(find(b"game --flag"), Some(c"/opt/game".to_owned()));
        assert_eq!(find(b"other"), Some(CString::default()));
        for denied in [&b"game"[..], b"game --flag; id", b"twice", b"greeter-only"] {
            assert_eq!(find(denied), None);
        }
        let relative = b"# vibeshine-session-commands-v2\ndesktop\t\ta\ndesktop\topt\tb\n";
        assert_eq!(find_command(relative, b"desktop", b"a"), None);
        assert_eq!(find_command(b"desktop\t\ta\n", b"desktop", b"a"), None);
    }

    #[test]
    fn the_directory_is_that_of_the_first_shell_word() {
        let get = |command: &str| {
            get_executable_directory(command.as_bytes())
                .map(|directory| directory.into_string().unwrap())
        };
        for (command, directory) in [
            ("  /usr/games/game --flag", "/usr/games"),
            ("'/opt/Game Folder'/bin/game --flag", "/opt/Game Folder/bin"),
            ("/opt/Game\\ Folder/bin/game", "/opt/Game Folder/bin"),
            ("\"/opt/a\\q/bin/game\" --flag", "/opt/a\\q/bin"),
            ("/game", "/"),
        ] {
            assert_eq!(get(command).as_deref(), Some(directory));
        }
        for command in [
            "'/opt/game",
            "/opt/game\\",
            "\"\" --flag",
            "https://example.invalid/game",
            "./relative-game",
            "definitely-not-an-executable",
        ] {
            assert_eq!(get(command), None);
        }
    }
}
