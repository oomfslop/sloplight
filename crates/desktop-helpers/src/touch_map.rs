//! Assigns the server's virtual touch device to an output of KWin

use std::collections::HashMap;
use std::time::{Duration, Instant};

use async_io::Timer;
use linux_helpers::process::{get_arguments, print_error, set_signal_handlers, unblock_signals};
use linux_helpers::touch_policy::is_touch_map_safe;
use nix::sys::signal::{SigHandler, Signal};
use wayland_client::protocol::{wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use zbus::zvariant::{OwnedValue, Value};

use crate::dbus::{BUS, Object};
use crate::wayland::connect_to_compositor;

const DEVICE_INTERFACE: &str = "org.kde.KWin.InputDevice";
const RETRY: i32 = 1;
const OTHER_COMPOSITOR: i32 = 3;
const REFUSED: i32 = 126;

struct Output {
    global: u32,
    name: String,
}

/// The enabled outputs of the compositor. One connection stays open through the assignment, so
/// that a removed and recreated connector cannot pass for the same output.
#[derive(Default)]
struct Outputs(Vec<Output>);

impl Dispatch<wl_registry::WlRegistry, ()> for Outputs {
    fn event(
        outputs: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == wl_output::WlOutput::interface().name && version >= 4 => {
                registry.bind::<wl_output::WlOutput, _, _>(name, 4, queue, name);
                outputs.0.push(Output {
                    global: name,
                    name: String::new(),
                });
            }
            wl_registry::Event::GlobalRemove { name } => {
                outputs.0.retain(|output| output.global != name);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for Outputs {
    fn event(
        outputs: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event
            && let Some(output) = outputs.0.iter_mut().find(|output| output.global == *global)
        {
            output.name = name;
        }
    }
}

impl Outputs {
    /// The only output of this name
    fn find(&self, name: &str) -> Option<u32> {
        if self.0.len() > 64 {
            return None;
        }
        let mut matches = self.0.iter().filter(|output| output.name == name);
        let output = matches.next()?;
        matches.next().is_none().then_some(output.global)
    }
}

/// A result other than `RETRY` is final
async fn map_device(bus: &zbus::Connection, node: &str, output: &str) -> i32 {
    // Pin validation, mutation and readback to one compositor. A replacement must never receive a
    // Set authorized against the preceding owner's device.
    let Some(owner) = BUS
        .call::<String>(bus, "GetNameOwner", &"org.kde.KWin", 200)
        .await
    else {
        return RETRY;
    };
    let device = Object {
        destination: &owner,
        path: &format!("/org/kde/KWin/InputDevice/{node}"),
        interface: "org.freedesktop.DBus.Properties",
    };
    let Some(properties) = device
        .call::<HashMap<String, OwnedValue>>(bus, "GetAll", &DEVICE_INTERFACE, 200)
        .await
    else {
        // The new uinput device may not be registered yet.
        return RETRY;
    };
    let get = |name: &str| properties.get(name).map(|value| &**value);
    let get_text = |name: &str| match get(name) {
        Some(Value::Str(text)) => Some(text.as_str()),
        _ => None,
    };
    let is_ours = matches!(get("vendor"), Some(Value::U32(0xBEEF)))
        && matches!(get("product"), Some(Value::U32(0xDEAD)))
        && matches!(get("touch"), Some(Value::Bool(true)))
        && get_text("sysName") == Some(node)
        && get_text("name").is_some_and(|name| {
            name == "Touch passthrough" || name.starts_with("Touch passthrough (seat")
        });
    if !is_ours {
        // Never change a physical input device.
        return REFUSED;
    }
    if get_text("outputName") == Some(output) {
        return 0;
    }
    let assignment = (DEVICE_INTERFACE, "outputName", Value::from(output));
    if device
        .call::<()>(bus, "Set", &assignment, 200)
        .await
        .is_none()
    {
        return RETRY;
    }
    let assigned = device
        .call::<OwnedValue>(bus, "Get", &(DEVICE_INTERFACE, "outputName"), 200)
        .await;
    match assigned.as_deref() {
        Some(Value::Str(name)) if name.as_str() == output => 0,
        _ => RETRY,
    }
}

async fn map(node: &str, output: &str) -> i32 {
    let Ok(bus) = zbus::Connection::session().await else {
        return RETRY;
    };
    match BUS
        .call::<bool>(&bus, "NameHasOwner", &"org.kde.KWin", 200)
        .await
    {
        None => return RETRY,
        // Other compositors retain their usual touch handling.
        Some(false) => return OTHER_COMPOSITOR,
        Some(true) => {}
    }
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let result = map_device(&bus, node, output).await;
        if result != RETRY {
            return result;
        }
        Timer::after(Duration::from_millis(50)).await;
        if Instant::now() >= deadline {
            return RETRY;
        }
    }
}

fn map_to_existing_output(node: &str, output: &str) -> Option<i32> {
    // SAFETY: nothing has started a thread
    let connection = unsafe { connect_to_compositor() }.ok()?;
    let mut queue: EventQueue<Outputs> = connection.new_event_queue();
    let mut outputs = Outputs::default();
    connection.display().get_registry(&queue.handle(), ());
    queue.roundtrip(&mut outputs).ok()?;
    queue.roundtrip(&mut outputs).ok()?;
    let target = outputs.find(output)?;
    queue.roundtrip(&mut outputs).ok()?;
    let is_available = |outputs: &Outputs| outputs.0.iter().any(|output| output.global == target);
    if !is_available(&outputs) {
        return None;
    }
    let result = zbus::block_on(map(node, output));
    // outputName readback alone is insufficient: KWin can echo a name for an output which no
    // longer exists. Retain the same wl_output identity.
    queue.roundtrip(&mut outputs).ok()?;
    is_available(&outputs).then_some(result)
}

pub fn run() -> i32 {
    let arguments = get_arguments();
    let [_, node, output] = &arguments[..] else {
        return 2;
    };
    // Bound session-bus connection/authentication as well as property requests.
    let signals = [
        Signal::SIGALRM,
        Signal::SIGTERM,
        Signal::SIGINT,
        Signal::SIGHUP,
    ];
    let _ = set_signal_handlers(&signals, SigHandler::SigDfl);
    let _ = unblock_signals(&signals);
    unsafe { libc::alarm(3) };
    if !is_touch_map_safe(node.to_bytes(), output.to_bytes()) {
        return REFUSED;
    }
    let (node, output) = (node.to_str().unwrap(), output.to_str().unwrap());
    let result = map_to_existing_output(node, output).unwrap_or(1);
    if result != 0 && result != OTHER_COMPOSITOR {
        print_error(
            format!("vibeshine-touch-map: unable to map {node} to {output} ({result})\n")
                .as_bytes(),
        );
    }
    result
}
