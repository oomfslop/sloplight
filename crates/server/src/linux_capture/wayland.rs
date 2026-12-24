//! Connections to a Wayland compositor, and its outputs

use std::env;
use std::io::{self, ErrorKind};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use log::{debug, error, info};
use socket2::{Domain, SockAddr, Socket, Type};
use wayland_client::backend::protocol::Message;
use wayland_client::backend::{Backend, ObjectData, ObjectId, WaylandError};
use wayland_client::protocol::wl_output::{self, WlOutput};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::{__interfaces::WL_OUTPUT_INTERFACE, wl_display};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1;
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_manager_v1::ZxdgOutputManagerV1;
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_v1::{self, ZxdgOutputV1};
use wayland_protocols_wlr::screencopy::v1::client::zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1;

use super::wlr::{Allocator, Copy};

/// When to give up on a compositor
pub(super) struct Bound<'a> {
    pub(super) deadline: Instant,
    pub(super) is_allowed: &'a dyn Fn() -> bool,
}

impl Bound<'_> {
    /// How long to wait before the next check
    fn check(&self) -> io::Result<Duration> {
        if !(self.is_allowed)() {
            return Err(io::Error::other("cancelled"));
        }
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ErrorKind::TimedOut.into());
        }
        Ok(remaining.min(Duration::from_millis(50)))
    }
}

/// Events of one file descriptor; none for an interrupted wait
pub(super) fn poll(fd: &impl AsRawFd, events: i16, timeout: Option<Duration>) -> io::Result<i16> {
    let mut poll = libc::pollfd {
        fd: fd.as_raw_fd(),
        events,
        revents: 0,
    };
    let timeout = timeout.map_or(-1, |timeout| {
        timeout.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32
    });
    match unsafe { libc::poll(&mut poll, 1, timeout) } {
        -1 => match io::Error::last_os_error() {
            e if e.kind() == ErrorKind::Interrupted => Ok(0),
            e => Err(e),
        },
        _ => Ok(poll.revents),
    }
}

#[derive(Default)]
struct SyncData(AtomicBool);

impl ObjectData for SyncData {
    fn event(
        self: Arc<Self>,
        _backend: &Backend,
        _message: Message<ObjectId, OwnedFd>,
    ) -> Option<Arc<dyn ObjectData>> {
        self.0.store(true, Ordering::Relaxed);
        None
    }

    fn destroyed(&self, _id: ObjectId) {}
}

fn connect_socket(name: &str, bound: Option<&Bound>) -> io::Result<UnixStream> {
    let runtime_dir = env::var_os("XDG_RUNTIME_DIR").unwrap_or_default();
    let path = Path::new(&runtime_dir).join(name);
    if name.is_empty() || !path.is_absolute() {
        return Err(ErrorKind::NotFound.into());
    }
    let address = SockAddr::unix(path)?;
    let socket = Socket::new(Domain::UNIX, Type::STREAM.cloexec().nonblocking(), None)?;
    loop {
        let wait = bound.map_or(Ok(Duration::from_millis(50)), Bound::check)?;
        match socket.connect(&address) {
            Ok(()) => return Ok(OwnedFd::from(socket).into()),
            // The compositor has yet to accept the clients before
            Err(e) if e.kind() == ErrorKind::WouldBlock => thread::sleep(wait),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

pub(super) struct Client<S: 'static> {
    pub(super) state: S,
    pub(super) queue: EventQueue<S>,
    pub(super) connection: Connection,
}

impl<S: Dispatch<WlRegistry, ()> + 'static> Client<S> {
    pub(super) fn connect(name: &str, state: S, bound: Option<&Bound>) -> io::Result<Self> {
        let connection =
            Connection::from_socket(connect_socket(name, bound)?).map_err(io::Error::other)?;
        let queue = connection.new_event_queue();
        connection.display().get_registry(&queue.handle(), ());
        Ok(Self {
            state,
            queue,
            connection,
        })
    }

    /// Handles the events that arrive in time; false if there were none
    pub(super) fn dispatch(&mut self, timeout: Option<Duration>) -> io::Result<bool> {
        if self
            .queue
            .dispatch_pending(&mut self.state)
            .map_err(io::Error::other)?
            > 0
        {
            return Ok(true);
        }
        let mut events = libc::POLLIN;
        match self.queue.flush() {
            Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {
                events |= libc::POLLOUT;
            }
            result => result.map_err(io::Error::other)?,
        }
        if let Some(guard) = self.queue.prepare_read() {
            let ready = poll(&guard.connection_fd(), events, timeout)?;
            if ready & libc::POLLIN == 0 {
                return if ready & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                    Err(ErrorKind::BrokenPipe.into())
                } else {
                    Ok(false)
                };
            }
            match guard.read() {
                Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {}
                result => {
                    result.map_err(io::Error::other)?;
                }
            }
        }
        self.queue
            .dispatch_pending(&mut self.state)
            .map_err(io::Error::other)?;
        Ok(true)
    }

    pub(super) fn roundtrip(&mut self, bound: Option<&Bound>) -> io::Result<()> {
        let done = Arc::new(SyncData::default());
        self.connection
            .send_request(
                &self.connection.display(),
                wl_display::Request::Sync {},
                Some(done.clone()),
            )
            .map_err(|_| io::Error::from(ErrorKind::BrokenPipe))?;
        while !done.0.load(Ordering::Relaxed) {
            self.dispatch(bound.map(Bound::check).transpose()?)?;
        }
        self.queue
            .dispatch_pending(&mut self.state)
            .map_err(io::Error::other)?;
        Ok(())
    }
}

/// Binds the newest version both sides know
pub(super) fn bind<I, U, S>(
    registry: &WlRegistry,
    name: u32,
    version: u32,
    queue: &QueueHandle<S>,
    data: U,
) -> I
where
    I: Proxy + 'static,
    U: Send + Sync + 'static,
    S: Dispatch<I, U> + 'static,
{
    registry.bind(name, version.min(I::interface().version), queue, data)
}

#[derive(Clone, Debug, Default)]
pub(super) struct Monitor {
    pub(super) name: String,
    pub(super) description: String,
    pub(super) x: i32,
    pub(super) y: i32,
    pub(super) width: i32,
    pub(super) height: i32,
    pub(super) logical_width: i32,
    pub(super) logical_height: i32,
}

#[derive(Default)]
pub(super) struct Compositor {
    pub(super) monitors: Vec<Monitor>,
    pub(super) outputs: Vec<WlOutput>,
    pub(super) output_manager: Option<ZxdgOutputManagerV1>,
    pub(super) screencopy_manager: Option<ZwlrScreencopyManagerV1>,
    pub(super) dmabuf: Option<ZwpLinuxDmabufV1>,
    pub(super) copy: Copy,
    pub(super) allocator: Allocator,
}

impl Dispatch<WlRegistry, ()> for Compositor {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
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
                debug!("[wayland] Available interface: {interface}({name}) version {version}");
                if interface == WL_OUTPUT_INTERFACE.name {
                    let index = state.outputs.len();
                    state
                        .outputs
                        .push(registry.bind(name, version.min(2), queue, index));
                    state.monitors.push(Monitor::default());
                } else if interface == ZxdgOutputManagerV1::interface().name {
                    state.output_manager = Some(bind(registry, name, version, queue, ()));
                } else if interface == ZwlrScreencopyManagerV1::interface().name {
                    state.screencopy_manager = Some(bind(registry, name, version, queue, ()));
                } else if interface == ZwpLinuxDmabufV1::interface().name {
                    state.dmabuf = Some(bind(registry, name, version, queue, ()));
                } else {
                    return;
                }
                info!("[wayland] Found interface: {interface}({name}) version {version}");
            }
            wl_registry::Event::GlobalRemove { name } => info!("[wayland] Delete: {name}"),
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, usize> for Compositor {
    fn event(
        state: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        &index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Mode { width, height, .. } = event {
            info!("[wayland] Resolution: {width}x{height}");
            state.monitors[index].width = width;
            state.monitors[index].height = height;
        }
    }
}

impl Dispatch<ZxdgOutputV1, usize> for Compositor {
    fn event(
        state: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        &index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let monitor = &mut state.monitors[index];
        match event {
            zxdg_output_v1::Event::Name { name } => {
                info!("[wayland] Name: {name}");
                monitor.name = name;
            }
            zxdg_output_v1::Event::Description { description } => {
                info!("[wayland] Found monitor: {description}");
                monitor.description = description;
            }
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                info!("[wayland] Offset: {x}x{y}");
                (monitor.x, monitor.y) = (x, y);
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                info!("[wayland] Logical size: {width}x{height}");
                (monitor.logical_width, monitor.logical_height) = (width, height);
            }
            _ => {}
        }
    }
}

delegate_noop!(Compositor: ZxdgOutputManagerV1);
delegate_noop!(Compositor: ZwlrScreencopyManagerV1);
delegate_noop!(Compositor: ignore ZwpLinuxDmabufV1);

impl Client<Compositor> {
    /// Connects to WAYLAND_DISPLAY and finds its interfaces
    pub(super) fn open_session(bound: Option<&Bound>) -> Option<Self> {
        let Ok(name) = env::var("WAYLAND_DISPLAY") else {
            error!("[wayland] Environment variable WAYLAND_DISPLAY has not been defined");
            return None;
        };
        let client = Self::connect(&name, Compositor::default(), bound).and_then(|mut client| {
            info!("[wayland] Found display [{name}]");
            client.roundtrip(bound)?;
            Ok(client)
        });
        client
            .inspect_err(|e| error!("[wayland] Couldn't connect to Wayland display: {name}: {e}"))
            .ok()
    }

    /// Finds what the outputs are; needs the output manager
    pub(super) fn find_monitors(&mut self, bound: Option<&Bound>) -> io::Result<()> {
        let manager = self
            .state
            .output_manager
            .as_ref()
            .ok_or(io::Error::from(ErrorKind::Unsupported))?;
        for (index, output) in self.state.outputs.iter().enumerate() {
            manager.get_xdg_output(output, &self.queue.handle(), index);
        }
        self.roundtrip(bound)
    }
}

pub(super) fn get_monitors() -> Vec<Monitor> {
    let Some(mut client) = Client::open_session(None) else {
        return Vec::new();
    };
    if client.state.output_manager.is_none() {
        error!("[wayland] Missing Wayland wire XDG_OUTPUT");
        return Vec::new();
    }
    match client.find_monitors(None) {
        Ok(()) => client.state.monitors,
        Err(e) => {
            error!("[wayland] Couldn't get the outputs: {e}");
            Vec::new()
        }
    }
}
