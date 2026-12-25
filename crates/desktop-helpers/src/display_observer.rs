//! Prints the power state of KWin's outputs, and with --watch every later change

use std::io::{self, Write};

use linux_helpers::capabilities::set_no_new_privileges;
use linux_helpers::process::get_arguments;
use rustix::process::{getegid, geteuid, getgid, getuid};
use wayland_client::protocol::{wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols_plasma::dpms::client::org_kde_kwin_dpms::{self, OrgKdeKwinDpms};
use wayland_protocols_plasma::dpms::client::org_kde_kwin_dpms_manager::OrgKdeKwinDpmsManager;

use crate::wayland::connect_to_compositor;

#[derive(Clone, Default, PartialEq, Eq)]
struct Layout {
    position: (i32, i32),
    transform: u32,
    mode: (i32, i32, i32),
    scale: i32,
}

struct Output {
    global: u32,
    output: wl_output::WlOutput,
    dpms: Option<OrgKdeKwinDpms>,
    name: Option<String>,
    is_supported: Option<bool>,
    mode: Option<u32>,
    layout: Layout,
    has_changed: bool,
}

#[derive(Default)]
struct Observer {
    manager: Option<OrgKdeKwinDpmsManager>,
    outputs: Vec<Output>,
    has_failed: bool,
    is_watching: bool,
    is_ready: bool,
}

fn print_line(line: &str) {
    let mut output = io::stdout();
    let result = output
        .write_all(format!("{line}\n").as_bytes())
        .and_then(|()| output.flush());
    if result.is_err() {
        // A closed consumer is an ordinary cancellation path.
        std::process::exit(0);
    }
}

fn is_valid_name(name: &str) -> bool {
    (1..=127).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
}

impl Output {
    fn print_power(&self, is_watching: bool) {
        if let (Some(name), Some(is_supported), Some(mode)) =
            (&self.name, self.is_supported, self.mode)
        {
            let prefix = if is_watching { "S\t" } else { "" };
            print_line(&format!(
                "{prefix}{name}\t{}\t{mode}",
                u8::from(is_supported)
            ));
        }
    }

    fn print_change(&self) {
        if let Some(name) = &self.name {
            print_line(&format!("T\t{name}"));
        }
    }
}

impl Observer {
    fn get_output(&mut self, global: u32) -> Option<&mut Output> {
        self.outputs
            .iter_mut()
            .find(|output| output.global == global)
    }

    fn observe_power(&mut self, queue: &QueueHandle<Self>) {
        let Some(manager) = &self.manager else {
            return;
        };
        for output in &mut self.outputs {
            if output.dpms.is_none() {
                output.dpms = Some(manager.get(&output.output, queue, output.global));
            }
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for Observer {
    fn event(
        observer: &mut Self,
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
            } => {
                if interface == OrgKdeKwinDpmsManager::interface().name {
                    if observer.manager.is_none() {
                        observer.manager = Some(registry.bind(name, version.min(1), queue, ()));
                    }
                } else if interface == wl_output::WlOutput::interface().name && version >= 4 {
                    if observer.outputs.len() >= 64 {
                        observer.has_failed = true;
                        return;
                    }
                    observer.outputs.push(Output {
                        global: name,
                        output: registry.bind(name, 4, queue, name),
                        dpms: None,
                        name: None,
                        is_supported: None,
                        mode: None,
                        layout: Layout::default(),
                        has_changed: false,
                    });
                }
                observer.observe_power(queue);
            }
            wl_registry::Event::GlobalRemove { name } => {
                let is_reported = observer.is_watching && observer.is_ready;
                for output in observer
                    .outputs
                    .extract_if(.., |output| output.global == name)
                {
                    if is_reported {
                        output.print_change();
                    }
                    if let Some(dpms) = output.dpms {
                        dpms.release();
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for Observer {
    fn event(
        observer: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let is_watching = observer.is_watching;
        let is_reported = is_watching && observer.is_ready;
        let Some(output) = observer.get_output(*global) else {
            return;
        };
        let mut layout = output.layout.clone();
        match event {
            wl_output::Event::Geometry {
                x, y, transform, ..
            } => {
                layout.position = (x, y);
                layout.transform = transform.into();
            }
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                refresh,
            } if flags.contains(wl_output::Mode::Current) => {
                layout.mode = (width, height, refresh);
            }
            wl_output::Event::Scale { factor } => layout.scale = factor,
            wl_output::Event::Name { name } if is_valid_name(&name) => {
                output.name = Some(name);
                output.has_changed = true;
                output.print_power(is_watching);
            }
            wl_output::Event::Done => {
                if is_reported && output.has_changed {
                    output.print_change();
                }
                output.has_changed = false;
            }
            _ => {}
        }
        output.has_changed |= layout != output.layout;
        output.layout = layout;
    }
}

impl Dispatch<OrgKdeKwinDpms, u32> for Observer {
    fn event(
        observer: &mut Self,
        _: &OrgKdeKwinDpms,
        event: org_kde_kwin_dpms::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let is_watching = observer.is_watching;
        let Some(output) = observer.get_output(*global) else {
            return;
        };
        match event {
            org_kde_kwin_dpms::Event::Supported { supported } => {
                output.is_supported = Some(supported != 0);
            }
            org_kde_kwin_dpms::Event::Mode { mode } => output.mode = Some(mode),
            org_kde_kwin_dpms::Event::Done => output.print_power(is_watching),
            _ => {}
        }
    }
}

delegate_noop!(Observer: OrgKdeKwinDpmsManager);

/// Err where the session has no KWin, or it's gone
fn observe(is_watching: bool) -> Result<(), Box<dyn std::error::Error>> {
    // SAFETY: nothing has started a thread
    let connection = unsafe { connect_to_compositor() }?;
    let mut queue: EventQueue<Observer> = connection.new_event_queue();
    let mut observer = Observer {
        is_watching,
        ..Observer::default()
    };
    connection.display().get_registry(&queue.handle(), ());
    queue.roundtrip(&mut observer)?;
    if observer.has_failed || (observer.manager.is_none() && !is_watching) {
        return Ok(());
    }
    queue.roundtrip(&mut observer)?;
    unsafe { libc::alarm(0) };
    // One subscription remains idle between compositor events. Its initial state only seeds the
    // host baseline; it is not a monitor wake.
    if is_watching && !observer.has_failed {
        observer.is_ready = true;
        print_line("READY");
        while !observer.has_failed {
            queue.blocking_dispatch(&mut observer)?;
        }
    }
    Ok(())
}

pub fn run() -> i32 {
    let is_watching = match &get_arguments()[..] {
        [_] => false,
        [_, option] if option.as_c_str() == c"--watch" => true,
        _ => return 126,
    };
    if getuid().is_root()
        || geteuid() != getuid()
        || getegid() != getgid()
        || set_no_new_privileges().is_err()
    {
        return 126;
    }
    unsafe { libc::alarm(4) };
    // An unsupported or unavailable session is unknown to the caller, not a failure
    let _ = observe(is_watching);
    0
}
