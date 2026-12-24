use std::ffi::{CStr, CString};

use regex_lite::Regex;

use super::commands::authorize_command;
use super::identity::{SessionIdentity, has_numeric_suffix, is_safe_text, parse_number};
use crate::display_fence::is_valid_context;
use crate::process::print_error;
use crate::protocol::{Header, MAX_ARGUMENTS, MAX_DISPLAY_PROPERTIES, MAX_MESSAGE, REQUEST};
use crate::touch_policy::is_touch_map_safe;

/// The operation and its arguments, with the session generation they're for
pub struct Request<'a> {
    pub generation: u64,
    pub arguments: Vec<&'a CStr>,
}

impl<'a> Request<'a> {
    pub fn decode(packet: &'a [u8]) -> Option<Self> {
        if packet.len() > MAX_MESSAGE {
            return None;
        }
        let (header, mut payload) = Header::split(packet)?;
        if header.kind != REQUEST
            || header.status != 0
            || header.generation == 0
            || !(1..=MAX_ARGUMENTS).contains(&(header.argument_count as usize))
        {
            return None;
        }
        let mut arguments = Vec::with_capacity(header.argument_count as usize);
        for _ in 0..header.argument_count {
            let argument = CStr::from_bytes_until_nul(payload).ok()?;
            if !is_safe_text(argument.to_bytes(), 65535, true) {
                return None;
            }
            payload = &payload[argument.to_bytes_with_nul().len()..];
            arguments.push(argument);
        }
        payload.is_empty().then_some(Self {
            generation: header.generation,
            arguments,
        })
    }

    pub fn get_operation(&self) -> &'a [u8] {
        self.arguments[0].to_bytes()
    }

    /// The context, if this is the operation and has nothing else
    pub fn get_display_context(&self, operation: &[u8]) -> Option<&'a [u8; 32]> {
        match self.arguments[..] {
            [name, context]
                if name.to_bytes() == operation && is_valid_context(context.to_bytes()) =>
            {
                context.to_bytes().try_into().ok()
            }
            _ => None,
        }
    }

    pub fn has_bounded_reply(&self) -> bool {
        match self.get_operation() {
            b"display-query" | b"display-apply" => true,
            b"display-observe" => self.arguments.len() == 1,
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayLock {
    Unused,
    IfHeld,
    Required,
}

/// What the worker does after it became the session's user
#[derive(Debug, PartialEq, Eq)]
pub enum Launch {
    Execute {
        path: &'static CStr,
        arguments: Vec<CString>,
        lock: DisplayLock,
    },
    /// In a transient unit of the user's service manager
    Service {
        arguments: Vec<CString>,
        directory: CString,
        has_wayland_hdr: bool,
    },
}

fn to_arguments(arguments: &[&CStr]) -> Vec<CString> {
    arguments
        .iter()
        .map(|argument| (*argument).into())
        .collect()
}

fn execute(path: &'static CStr, arguments: &[&CStr]) -> Launch {
    Launch::Execute {
        path,
        arguments: to_arguments(arguments),
        lock: DisplayLock::Unused,
    }
}

fn start_service(arguments: &[&CStr]) -> Launch {
    Launch::Service {
        arguments: to_arguments(arguments),
        directory: CString::default(),
        has_wayland_hdr: false,
    }
}

const PACTL: &CStr = c"/usr/bin/pactl";
const DISPLAY_POWER: &CStr = c"/usr/libexec/vibeshine/vibeshine-display-power";
const DISPLAY_OBSERVER: &CStr = c"/usr/libexec/vibeshine/vibeshine-display-observer";
const PROVIDER_SCAN: &CStr = c"/usr/libexec/vibeshine/vibeshine-provider-scan";
const APP_FOCUS: &CStr = c"/usr/libexec/vibeshine/vibeshine-app-focus";
const STEAM_LAUNCH: &CStr = c"/usr/libexec/vibeshine/vibeshine-steam-launch";

fn are_display_properties_safe(properties: &[&CStr]) -> bool {
    if !(1..=MAX_DISPLAY_PROPERTIES).contains(&properties.len()) {
        return false;
    }
    let expression = Regex::new(
        r"^output\.[A-Za-z0-9_-]+\.(enable|disable|rotation\.(none|left|inverted|right|flipped|flipped90|flipped180|flipped270)|vrrpolicy\.always|hdr\.(enable|disable)|mode\.[A-Za-z0-9_-]+|scale\.[0-9]+(\.[0-9]+)?|position\.-?[0-9]+,-?[0-9]+|priority\.[0-9]+|addCustomMode\.[1-9][0-9]*\.[1-9][0-9]*\.[1-9][0-9]*\.reduced)$",
    )
    .unwrap();
    let rejected = properties.iter().position(|property| {
        !is_safe_text(property.to_bytes(), 512, false)
            || !property
                .to_str()
                .is_ok_and(|text| expression.is_match(text))
    });
    if let Some(index) = rejected {
        // Avoid reflecting arbitrary control bytes from rejected input.
        print_error(
            format!(
                "vibeshine-session-broker: rejected display argument {}\n",
                index + 1
            )
            .as_bytes(),
        );
    }
    rejected.is_none()
}

fn is_sink_name_safe(name: &[u8]) -> bool {
    (1..=127).contains(&name.len())
        && name
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-.@".contains(byte))
}

fn is_flag(value: &[u8]) -> bool {
    matches!(value, b"0" | b"1")
}

/// Everything of a direct launch after the application
fn is_launch_policy_safe(policy: &[&[u8]; 11]) -> bool {
    let [
        provider,
        limit_millihz,
        preset,
        graph,
        method,
        smooth_motion,
        graphics_queue,
        hdr,
        wayland_hdr,
        dualsense,
        playstation_controller,
    ] = *policy;
    let Some(limit_millihz) = parse_number(limit_millihz, 0, 1000000) else {
        return false;
    };
    let has_overlay = matches!(provider, b"mangohud" | b"mangohud-proton");
    let is_limited = has_overlay || provider == b"proton";
    let flags = [
        graph,
        smooth_motion,
        graphics_queue,
        hdr,
        wayland_hdr,
        dualsense,
        playstation_controller,
    ];
    (is_limited || provider == b"disabled")
        && matches!(preset, b"custom" | b"1" | b"2" | b"3" | b"4")
        && matches!(method, b"early" | b"late")
        && flags.into_iter().all(is_flag)
        && (if is_limited {
            limit_millihz >= 1000
        } else {
            limit_millihz == 0
        })
        && (has_overlay || (preset == b"custom" && graph == b"0"))
        && (provider == b"mangohud" || method == b"late")
        && (smooth_motion == b"1" || graphics_queue == b"0")
        && (is_limited || smooth_motion == b"1" || hdr == b"1" || dualsense == b"1")
        && (wayland_hdr == b"0" || hdr == b"1")
        && (playstation_controller == b"0" || dualsense == b"1")
}

fn is_global_limiter_safe(arguments: &[&[u8]; 8]) -> bool {
    let [
        provider,
        limit_millihz,
        preset,
        graph,
        method,
        color_mode,
        wayland_hdr,
        dualsense,
    ] = *arguments;
    matches!(color_mode, b"sdr" | b"sdr10" | b"hdr")
        && (wayland_hdr == b"0" || (wayland_hdr == b"1" && color_mode == b"hdr"))
        // Reuse the stricter direct-launch validator. Its HDR bit is only a feature-presence
        // sentinel here; the color mode remains the validated mode passed to the global hook.
        && is_launch_policy_safe(&[
            provider,
            limit_millihz,
            preset,
            graph,
            method,
            b"0",
            b"0",
            b"1",
            wayland_hdr,
            dualsense,
            b"0",
        ])
}

fn format_channel_map(value: &[u8], channels: usize, prefix: &str) -> Option<CString> {
    const POSITIONS: [&str; 8] = [
        "front-left",
        "front-right",
        "front-center",
        "lfe",
        "rear-left",
        "rear-right",
        "side-left",
        "side-right",
    ];
    let positions: Vec<&str> = value
        .split(|byte| *byte == b',')
        .map(|position| {
            parse_number(position, 0, channels as u64 - 1).map(|index| POSITIONS[index as usize])
        })
        .collect::<Option<_>>()?;
    (positions.len() == channels)
        .then(|| CString::new(format!("{prefix}{}", positions.join(","))).unwrap())
}

fn create_null_sink(layout: &[u8], channel_map: &[u8]) -> Option<Launch> {
    let (name, channels) = match layout {
        b"stereo" => ("sink-sunshine-stereo", 2),
        b"surround51" => ("sink-sunshine-surround51", 6),
        b"surround71" => ("sink-sunshine-surround71", 8),
        _ => return None,
    };
    let channel_map = format_channel_map(channel_map, channels, "channel_map=")?;
    let to_text = |text: String| CString::new(text).unwrap();
    Some(execute(
        PACTL,
        &[
            c"pactl",
            c"load-module",
            c"module-null-sink",
            &to_text(format!("sink_name={name}")),
            c"format=float32",
            c"rate=48000",
            &to_text(format!("channels={channels}")),
            &channel_map,
            &to_text(format!("sink_properties=device.description={name}")),
        ],
    ))
}

fn capture_audio(
    rate: &[u8],
    channels: &[u8],
    frames: &[u8],
    channel_map: &[u8],
) -> Option<Launch> {
    let rate = parse_number(rate, 8000, 192000)?;
    let channels = parse_number(channels, 2, 8).filter(|channels| matches!(channels, 2 | 6 | 8))?;
    let bytes = parse_number(frames, 1, 8192)? * channels * size_of::<f32>() as u64;
    let channel_map = format_channel_map(channel_map, channels as usize, "--channel-map=")?;
    let to_text = |text: String| CString::new(text).unwrap();
    Some(execute(
        c"/usr/bin/parec",
        &[
            c"parec",
            c"--record",
            c"--raw",
            c"--client-name=vibeshine",
            c"--stream-name=vibeshine-record",
            c"--device=@DEFAULT_MONITOR@",
            c"--format=float32le",
            &to_text(format!("--rate={rate}")),
            &to_text(format!("--channels={channels}")),
            &channel_map,
            &to_text(format!("--latency={bytes}")),
            &to_text(format!("--process-time={bytes}")),
        ],
    ))
}

/// The largest ID of a game of Steam or Lutris
fn get_maximum_id(provider: &[u8]) -> Option<u64> {
    match provider {
        b"steam" => Some(u32::MAX.into()),
        b"lutris" => Some(i64::MAX as u64),
        _ => None,
    }
}

fn is_foreground_target_safe(kind: &[u8], target: &[u8]) -> bool {
    if let Some(maximum) = get_maximum_id(kind) {
        return parse_number(target, 1, maximum).is_some();
    }
    // Compared as data to the selected user's active /proc executable, never executed or
    // interpreted by a shell. No filesystem contents are returned.
    kind == b"executable" && (1..=4096).contains(&target.len())
}

/// These are the two commands shipped in the default Linux apps.json. Treat them as fixed Steam
/// actions: a fresh install creates its command manifest before the host creates that catalog, and
/// upgrades preserve the manifest. Never interpret shell syntax or pass the original command to an
/// executor.
fn get_big_picture_uri(command: &[u8]) -> Option<&'static CStr> {
    match command {
        b"setsid steam steam://open/bigpicture" => Some(c"steam://open/bigpicture"),
        b"setsid steam steam://close/bigpicture" => Some(c"steam://close/bigpicture"),
        _ => None,
    }
}

fn plan_display_power(arguments: &[&CStr], lock: DisplayLock) -> Launch {
    Launch::Execute {
        path: DISPLAY_POWER,
        arguments: to_arguments(&[&[c"vibeshine-display-power"], arguments].concat()),
        lock,
    }
}

/// For both the desktop and the greeter
fn plan_session_request(arguments: &[&CStr], is_desktop: bool) -> Option<Launch> {
    let values: Vec<&[u8]> = arguments
        .iter()
        .map(|argument| argument.to_bytes())
        .collect();
    let launch = match values[..] {
        [b"display-query"] => execute(c"/usr/bin/kscreen-doctor", &[c"kscreen-doctor", c"-j"]),
        [b"display-observe"] => execute(DISPLAY_OBSERVER, &[c"vibeshine-display-observer"]),
        [b"display-observe-events"] => execute(
            DISPLAY_OBSERVER,
            &[c"vibeshine-display-observer", c"--watch"],
        ),
        [b"display-power"] => plan_display_power(
            &[if is_desktop { c"desktop" } else { c"greeter" }],
            DisplayLock::IfHeld,
        ),
        [b"display-wake"] => plan_display_power(&[c"wake"], DisplayLock::IfHeld),
        [b"display-retain"] => plan_display_power(
            &[if is_desktop {
                c"retain"
            } else {
                c"retain-greeter"
            }],
            DisplayLock::IfHeld,
        ),
        [b"touch-map", node, output] if is_touch_map_safe(node, output) => execute(
            c"/usr/libexec/vibeshine/vibeshine-touch-map",
            &[c"vibeshine-touch-map", arguments[1], arguments[2]],
        ),
        [b"display-apply", ..] if are_display_properties_safe(&arguments[1..]) => execute(
            c"/usr/bin/kscreen-doctor",
            &[&[c"kscreen-doctor"], &arguments[1..]].concat(),
        ),
        [b"audio-get-default"] => execute(PACTL, &[c"pactl", c"get-default-sink"]),
        [b"audio-list-sinks"] => execute(PACTL, &[c"pactl", c"list", c"short", c"sinks"]),
        [b"audio-list-sinks", b"details"] => {
            execute(PACTL, &[c"pactl", c"--format=json", c"list", c"sinks"])
        }
        [b"audio-set-default", name] if is_sink_name_safe(name) => {
            execute(PACTL, &[c"pactl", c"set-default-sink", arguments[1]])
        }
        [b"audio-create-null", layout, channel_map] => create_null_sink(layout, channel_map)?,
        [b"audio-remove-null", index] if parse_number(index, 0, u32::MAX as u64 - 1).is_some() => {
            execute(PACTL, &[c"pactl", c"unload-module", arguments[1]])
        }
        [b"audio-capture", rate, channels, frames, channel_map] => {
            capture_audio(rate, channels, frames, channel_map)?
        }
        _ => return None,
    };
    Some(launch)
}

fn plan_desktop_request(arguments: &[&CStr], role: &CStr, service_gid: u32) -> Option<Launch> {
    let values: Vec<&[u8]> = arguments
        .iter()
        .map(|argument| argument.to_bytes())
        .collect();
    let launch = match values[..] {
        [b"display-inhibit-v2", context] if is_valid_context(context) => {
            plan_display_power(&[c"inhibit-v2", arguments[1]], DisplayLock::Required)
        }
        // This is a short-lived handoff to the already-running desktop Steam daemon, not a
        // directly owned game process.  The broker worker has already dropped to the selected
        // desktop UID and validated its session endpoints, so execute the handoff here.  Wrapping
        // it in a transient user unit can fail before Steam is reached when the broker itself is
        // running inside systemd's hardened system-service namespace.
        [b"steam", id] if has_numeric_suffix(id, b"") => execute(
            c"/usr/bin/steam",
            &[c"/usr/bin/steam", c"-applaunch", arguments[1]],
        ),
        [b"global-limiter", ref policy @ ..]
            if <&[_; 8]>::try_from(policy).is_ok_and(is_global_limiter_safe) =>
        {
            let (policy, session) = arguments[1..].split_at(5);
            start_service(&[&[STEAM_LAUNCH, c"--global"], policy, &[c"0", c"0"], session].concat())
        }
        [b"steam-direct", id, ref policy @ ..]
            if parse_number(id, 1, u32::MAX.into()).is_some()
                && <&[_; 11]>::try_from(policy).is_ok_and(is_launch_policy_safe) =>
        {
            start_service(&[&[STEAM_LAUNCH], &arguments[1..]].concat())
        }
        // Apply the same ownership boundary to an already-running Lutris daemon.
        [operation @ (b"lutris" | b"lutris-wayland-hdr"), id]
            if has_numeric_suffix(id, b"") && id.len() < 160 - "lutris:rungameid/".len() =>
        {
            let uri = [&b"lutris:rungameid/"[..], id].concat();
            Launch::Service {
                arguments: to_arguments(&[c"/usr/bin/lutris", &CString::new(uri).unwrap()]),
                directory: CString::default(),
                has_wayland_hdr: operation == b"lutris-wayland-hdr",
            }
        }
        [
            b"managed-focus",
            provider,
            id,
            attempts,
            timeout,
            exit_on_first,
        ] if parse_number(id, 1, get_maximum_id(provider)?).is_some()
            && parse_number(attempts, 0, 100).is_some()
            && parse_number(timeout, 0, 300).is_some()
            && parse_number(exit_on_first, 0, 1).is_some() =>
        {
            start_service(&[&[APP_FOCUS, c"--managed"], &arguments[1..]].concat())
        }
        // KWin must read a temporary script from the desktop runtime directory.
        // ProtectHome=read-only in this broker namespace prevents creating it; observe through the
        // same supervised user boundary as managed focus.
        [b"rtx-hdr-foreground", kind, target] if is_foreground_target_safe(kind, target) => {
            start_service(&[&[APP_FOCUS, c"--foreground"], &arguments[1..]].concat())
        }
        [b"provider-steam-scan"] => execute(PROVIDER_SCAN, &[c"vibeshine-provider-scan", c"steam"]),
        [b"provider-lutris-scan"] => {
            execute(PROVIDER_SCAN, &[c"vibeshine-provider-scan", c"lutris"])
        }
        // The broker's hardened namespace cannot start Steam or write the session baseline
        // (ProtectHome, ProtectProc, TasksMax). Run the helper in the desktop session like other
        // application launches. It captures the game baseline there and never returns that state to
        // the broker.
        // HDR streams send app-wayland-hdr for the same catalog commands. Big Picture is still a
        // fixed Steam URI, not an HDR WSI launch, so both verbs map here.
        [b"app" | b"app-wayland-hdr", command] if get_big_picture_uri(command).is_some() => {
            start_service(&[
                STEAM_LAUNCH,
                c"--big-picture",
                get_big_picture_uri(command)?,
            ])
        }
        [operation @ (b"app" | b"app-wayland-hdr"), command] => Launch::Service {
            directory: authorize_command(role, command, service_gid)?,
            arguments: to_arguments(&[c"/bin/sh", c"-c", arguments[1], c"--"]),
            has_wayland_hdr: operation == b"app-wayland-hdr",
        },
        [operation] => {
            let separator = operation.iter().position(|byte| *byte == b':')?;
            let (kind, maximum) = match &operation[..separator] {
                b"provider-steam-artwork" => (c"steam-artwork", u32::MAX as u64),
                b"provider-lutris-artwork" => (c"lutris-artwork", i64::MAX as u64),
                _ => return None,
            };
            let id = &operation[separator + 1..];
            parse_number(id, 1, maximum)?;
            execute(
                PROVIDER_SCAN,
                &[c"vibeshine-provider-scan", kind, &CString::new(id).unwrap()],
            )
        }
        _ => return None,
    };
    Some(launch)
}

fn is_supported_on_hyprland(identity: &SessionIdentity, operation: &[u8], launch: &Launch) -> bool {
    let is_big_picture = matches!(launch, Launch::Service { arguments, .. }
        if arguments.get(1).is_some_and(|argument| argument.as_c_str() == c"--big-picture"));
    match operation {
        // X11/Proton launches need the bound Xwayland display.
        b"steam" | b"steam-direct" | b"lutris" => !identity.x_display.is_empty(),
        b"app" => !is_big_picture || !identity.x_display.is_empty(),
        b"display-observe" | b"display-observe-events" => true,
        _ => operation.starts_with(b"audio-") || operation.starts_with(b"provider-"),
    }
}

/// None if the session may not do this
pub fn plan_request(
    request: &Request,
    identity: &SessionIdentity,
    service_gid: u32,
) -> Option<Launch> {
    let operation = request.get_operation();
    let mut launch = plan_session_request(&request.arguments, identity.is_desktop());
    if launch.is_none() && identity.is_desktop() {
        launch = plan_desktop_request(&request.arguments, &identity.role, service_gid);
    }
    let print_rejection = |reason: &str, rest: String| {
        print_error(&[reason.as_bytes(), operation, rest.as_bytes()].concat());
    };
    let Some(launch) = launch else {
        print_rejection(
            "vibeshine-session-broker: rejected request '",
            format!(
                "' (argc={}, role={})\n",
                request.arguments.len() + 1,
                identity.role.to_string_lossy()
            ),
        );
        return None;
    };
    if identity.is_hyprland() && !is_supported_on_hyprland(identity, operation, &launch) {
        print_rejection(
            "vibeshine-session-broker: Hyprland KMS supports existing physical SDR outputs and native Wayland apps; request '",
            "' is unsupported\n".to_owned(),
        );
        return None;
    }
    Some(launch)
}

#[cfg(test)]
mod tests {
    use super::super::identity::tests::{create_desktop, create_greeter, create_hyprland};
    use super::*;

    fn encode(arguments: &[&str]) -> Vec<u8> {
        let payload: Vec<u8> = arguments
            .iter()
            .flat_map(|argument| argument.bytes().chain([0]))
            .collect();
        let header = Header {
            kind: REQUEST,
            payload_length: payload.len() as u32,
            argument_count: arguments.len() as u32,
            generation: 42,
            status: 0,
        };
        [&header.encode()[..], &payload].concat()
    }

    fn plan(identity: &SessionIdentity, arguments: &[&str]) -> Option<Launch> {
        plan_request(&Request::decode(&encode(arguments))?, identity, 0)
    }

    #[test]
    fn malformed_requests_are_refused() {
        let packet = encode(&["audio-set-default", "sink"]);
        let request = Request::decode(&packet).unwrap();
        assert_eq!(request.generation, 42);
        assert_eq!(request.arguments, [c"audio-set-default", c"sink"]);
        // Magic, version, kind, payload length, argument count, generation, status, reserved
        for offset in [0, 4, 6, 8, 12, 24, 28] {
            let mut changed = packet.clone();
            changed[offset] ^= 1;
            assert!(Request::decode(&changed).is_none(), "{offset}");
        }
        let mut without_generation = packet.clone();
        without_generation[16..24].fill(0);
        assert!(Request::decode(&without_generation).is_none());
        for length in 0..packet.len() {
            assert!(Request::decode(&packet[..length]).is_none());
        }
        assert!(Request::decode(&encode(&["a\nb"])).is_none());
        assert!(Request::decode(&encode(&[])).is_none());
    }

    #[test]
    fn the_largest_display_request_fits_and_a_larger_one_is_refused() {
        let mut arguments = vec!["display-apply"];
        arguments.resize(MAX_ARGUMENTS, "output.Virtual-8.enable");
        assert!(plan(&create_desktop(), &arguments).is_some());
        arguments.push("output.Virtual-8.enable");
        assert!(plan(&create_desktop(), &arguments).is_none());

        let half = "A".repeat((MAX_MESSAGE - Header::SIZE) / 2 - 1);
        let mut packet = encode(&[&half, &half]);
        assert_eq!(packet.len(), MAX_MESSAGE);
        assert!(Request::decode(&packet).is_some());
        packet = encode(&[&half, &(half.clone() + "A")]);
        assert!(Request::decode(&packet).is_none());
    }

    #[test]
    fn requests_outside_the_policy_are_refused() {
        let desktop = create_desktop();
        for allowed in [
            "display-query",
            "display-apply output.DP-1.rotation.flipped270 output.V.position.-3840,0 output.V.scale.1.25",
            "display-apply output.Virtual-2.addCustomMode.3840.2160.120000.reduced",
            "touch-map event27 Virtual-1",
            "audio-set-default alsa_output.pci-0000_01_00.1.hdmi-stereo@DEFAULT@",
            "audio-remove-null 7",
            "steam 42",
            "steam-direct 1182900 mangohud-proton 116000 3 1 late 0 0 1 1 0 0",
            "steam-direct 1182900 disabled 0 custom 0 late 1 1 0 0 0 0",
            "global-limiter mangohud 59940 custom 0 early sdr 0 0",
            "managed-focus lutris 42 3 15 0",
            "provider-steam-artwork:42",
        ] {
            let arguments: Vec<&str> = allowed.split(' ').collect();
            assert!(plan(&desktop, &arguments).is_some(), "{allowed}");
        }
        for refused in [
            "unknown",
            "display-query extra",
            "display-apply",
            "display-apply --help",
            "display-apply output.V.enable output.V.enable;id",
            "display-apply output.V.scale.-1",
            "display-apply output.V.mode../../bin/sh",
            "touch-map event27/../event1 Virtual-1",
            "touch-map event27 ../Virtual-1",
            "audio-set-default sink;command",
            "audio-remove-null -1",
            "audio-create-null stereo 0,2",
            "audio-create-null stereo 0,1,0",
            "audio-create-null mono 0",
            "audio-capture 48000 3 240 0,1,2",
            "steam 42;id",
            "steam-direct 0 proton 116000 custom 0 late 0 0 1 1 0 0",
            "steam-direct 42 proton 116.0 custom 0 late 0 0 1 1 0 0",
            "steam-direct 42 proton 116000 custom 0 late 0 0 0 1 0 0",
            "steam-direct 42 proton 116000 custom 0 late 0 0 0 0 0 1",
            "steam-direct 42 disabled 0 custom 0 late 0 0 0 0 0 0",
            "global-limiter mangohud 59940;id custom 0 late sdr 0 0",
            "global-limiter mangohud 59940 /tmp/preset 0 late sdr 0 0",
            "global-limiter mangohud 59940 custom 0 late sdr 1 0",
            "managed-focus epic 42 3 15 0",
            "managed-focus steam 42 101 15 0",
            "provider-steam-artwork:0",
            "provider-steam-artwork:4294967296",
            "provider-steam-artwork:42/../../etc/passwd",
            "app setsid",
        ] {
            let arguments: Vec<&str> = refused.split(' ').collect();
            assert_eq!(plan(&desktop, &arguments), None, "{refused}");
        }
    }

    #[test]
    fn the_greeter_starts_no_applications() {
        let greeter = create_greeter();
        assert!(plan(&greeter, &["display-power"]).is_some());
        for arguments in [
            &["steam", "42"][..],
            &["lutris", "42"],
            &["provider-steam-scan"],
            &["managed-focus", "steam", "42", "3", "15", "0"],
            &["app", "setsid steam steam://open/bigpicture"],
        ] {
            assert_eq!(plan(&greeter, arguments), None);
        }
    }

    #[test]
    fn hyprland_displays_cannot_be_changed() {
        let headless = create_hyprland("");
        let with_x = create_hyprland(":0");
        for arguments in [
            &["display-query"][..],
            &["display-apply", "output.DP-1.disable"],
            &["display-power"],
            &["display-wake"],
            &["touch-map", "event1", "DP-1"],
            &["managed-focus", "steam", "42", "3", "15", "0"],
            &["lutris-wayland-hdr", "7"],
        ] {
            assert_eq!(plan(&headless, arguments), None);
            assert_eq!(plan(&with_x, arguments), None);
        }
        for arguments in [
            &["steam", "42"][..],
            &["lutris", "7"],
            &["app", "setsid steam steam://open/bigpicture"],
        ] {
            assert_eq!(plan(&headless, arguments), None);
            assert!(plan(&with_x, arguments).is_some());
        }
        for arguments in [["display-observe"], ["provider-steam-scan"]] {
            assert!(plan(&headless, &arguments).is_some());
        }
    }

    #[test]
    fn only_the_fixed_big_picture_uris_reach_steam() {
        let Some(Launch::Service { arguments, .. }) = plan(
            &create_desktop(),
            &["app", "setsid steam steam://open/bigpicture"],
        ) else {
            panic!();
        };
        assert_eq!(
            arguments[1..],
            [c"--big-picture", c"steam://open/bigpicture"]
        );
        for command in [
            "setsid steam steam://open/bigpicture; touch /tmp/untrusted",
            "setsid steam steam://open/bigpicture --extra",
            "setsid steam steam://run/42",
            "/tmp/steam steam://open/bigpicture",
        ] {
            assert_eq!(get_big_picture_uri(command.as_bytes()), None);
        }
    }
}
