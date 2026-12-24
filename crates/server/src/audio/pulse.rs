use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::slice;
use std::sync::Mutex;

use libpulse_binding::callbacks::ListResult;
use libpulse_binding::channelmap::{Map, Position};
use libpulse_binding::context::{Context, FlagSet, State};
use libpulse_binding::def::{BufferAttr, INVALID_INDEX};
use libpulse_binding::error::PAErr;
use libpulse_binding::mainloop::standard::{IterateResult, Mainloop};
use libpulse_binding::operation::{self, Operation};
use libpulse_binding::sample::{Format, Spec};
use libpulse_binding::stream::Direction;
use libpulse_simple_binding::Simple;
use log::{debug, error, info, warn};

#[cfg(target_os = "linux")]
use super::session;
use super::{Request, SAMPLE_RATE, Sample, get_settings};

pub const POSITIONS: [Position; 8] = [
    Position::FrontLeft,
    Position::FrontRight,
    Position::FrontCenter,
    Position::Lfe,
    Position::RearLeft,
    Position::RearRight,
    Position::SideLeft,
    Position::SideRight,
];

/// The names, layouts and channel counts of our virtual sinks
pub const VIRTUAL_SINKS: [(&str, &str, usize); 3] = [
    ("sink-sunshine-stereo", "stereo", 2),
    ("sink-sunshine-surround51", "surround51", 6),
    ("sink-sunshine-surround71", "surround71", 8),
];

pub fn warn_silent_sink(sink: &str, muted: bool, zero_volume: bool) {
    if muted || zero_volume {
        warn!(
            "Audio capture sink [{sink}] is {}; the stream may be silent. Check this output in the desktop audio settings. Its mute and volume settings have been preserved.",
            if muted { "muted" } else { "at zero volume" }
        );
    }
}

pub enum Control {
    Server(Server),
    #[cfg(target_os = "linux")]
    Session(session::Control),
}

impl Control {
    pub fn open() -> Option<Self> {
        #[cfg(target_os = "linux")]
        if crate::display_power::is_machine_host() {
            return Some(Control::Session(session::Control::default()));
        }
        Server::connect().map(Control::Server)
    }

    pub fn get_sinks(&self) -> Option<Vec<String>> {
        match self {
            Control::Server(server) => server.get_sinks(),
            #[cfg(target_os = "linux")]
            Control::Session(session) => session.get_sinks(),
        }
    }

    pub fn set_sink(&self, sink: &str, _capture_only: bool) -> bool {
        match self {
            Control::Server(server) => server.set_sink(sink),
            #[cfg(target_os = "linux")]
            Control::Session(_) => session::set_sink(sink),
        }
    }

    pub fn restore(&self, sink: &str) {
        if !sink.is_empty() {
            self.set_sink(sink, false);
        }
    }

    pub fn open_microphone(&self, request: &Request) -> Option<Microphone> {
        match self {
            Control::Server(server) => server.open_microphone(request).map(Microphone::Server),
            #[cfg(target_os = "linux")]
            Control::Session(_) => session::open_microphone(request).map(Microphone::Session),
        }
    }
}

pub enum Microphone {
    Server(Capture),
    #[cfg(target_os = "linux")]
    Session(session::Capture),
}

impl Microphone {
    pub fn sample(&mut self) -> Sample {
        match self {
            Microphone::Server(capture) => capture.sample(),
            #[cfg(target_os = "linux")]
            Microphone::Session(capture) => capture.sample(),
        }
    }
}

struct Client {
    context: Context,
    mainloop: Mainloop,
}

// The reference counts inside are only touched through this struct, which a mutex guards.
unsafe impl Send for Client {}

impl Client {
    /// Runs a request and waits for its reply. False if it was cancelled, like by a lost server.
    fn run<Callback: ?Sized>(
        &mut self,
        start: impl FnOnce(&mut Context) -> Operation<Callback>,
    ) -> bool {
        // What happened since the last request, like the server going away
        while matches!(self.mainloop.iterate(false), IterateResult::Success(1..)) {}
        // Starting an operation panics in any other state
        if self.context.get_state() != State::Ready {
            error!("The PulseAudio connection is lost");
            return false;
        }
        let operation = start(&mut self.context);
        while operation.get_state() == operation::State::Running {
            if !self.mainloop.iterate(true).is_success() {
                return false;
            }
        }
        operation.get_state() == operation::State::Done
    }

    fn get_error(&self) -> PAErr {
        self.context.errno()
    }

    fn get_default_sink(&mut self) -> String {
        let name = Rc::new(RefCell::new(String::new()));
        let found = name.clone();
        if !self.run(|context| {
            context.introspect().get_server_info(move |server| {
                if let Some(name) = &server.default_sink_name {
                    *found.borrow_mut() = name.to_string();
                }
            })
        }) {
            error!("Couldn't get pulseaudio server info: {}", self.get_error());
        }
        name.take()
    }

    /// The name of the sink's monitor, empty if there is none
    fn get_monitor(&mut self, sink: &str) -> String {
        if sink.is_empty() {
            return String::new();
        }
        let monitor = Rc::new(RefCell::new(String::new()));
        let found = monitor.clone();
        let failed = Rc::new(Cell::new(false));
        let set_failed = failed.clone();
        let name = sink.to_owned();
        let finished = self.run(|context| {
            context
                .introspect()
                .get_sink_info_by_name(sink, move |result| match result {
                    ListResult::Item(info) => {
                        if let Some(monitor) = &info.monitor_source_name {
                            *found.borrow_mut() = monitor.to_string();
                        }
                        warn_silent_sink(&name, info.mute, info.volume.is_muted());
                    }
                    ListResult::End => {}
                    ListResult::Error => set_failed.set(true),
                })
        });
        if !finished || failed.get() {
            error!(
                "Couldn't get pulseaudio sink info for [{sink}]: {}",
                self.get_error()
            );
        }
        let monitor = monitor.take();
        info!("Found default monitor by name: {monitor}");
        monitor
    }

    fn load_virtual_sink(&mut self, name: &str, channels: usize) -> Option<u32> {
        let channel_map = POSITIONS[..channels]
            .iter()
            .filter_map(|position| Position::to_string(*position))
            .collect::<Vec<_>>()
            .join(",");
        let arguments = format!(
            "rate={SAMPLE_RATE} sink_name={name} format=float channels={channels} channel_map={channel_map} sink_properties=device.description={name}"
        );
        debug!("null-sink args: {arguments}");
        let module = Rc::new(Cell::new(INVALID_INDEX));
        let loaded = module.clone();
        self.run(|context| {
            context
                .introspect()
                .load_module("module-null-sink", &arguments, move |index| {
                    loaded.set(index);
                })
        });
        Some(module.get()).filter(|index| *index != INVALID_INDEX)
    }
}

pub struct Server {
    client: Mutex<Client>,
    /// The modules of our virtual sinks
    modules: Mutex<[Option<u32>; 3]>,
    requested_sink: Mutex<String>,
}

impl Server {
    fn connect() -> Option<Self> {
        let mut mainloop = Mainloop::new()?;
        let mut context = Context::new(&mainloop, "sunshine")?;
        debug!("Connecting to pulseaudio");
        if let Err(e) = context.connect(None, FlagSet::NOFLAGS, None) {
            error!("Couldn't connect to pulseaudio: {e}");
            return None;
        }
        loop {
            match context.get_state() {
                State::Ready => break,
                State::Failed | State::Terminated => {
                    debug!("PulseAudio context failed");
                    return None;
                }
                _ => {}
            }
            if !mainloop.iterate(true).is_success() {
                error!("Couldn't run pulseaudio main loop");
                return None;
            }
        }
        Some(Server {
            client: Mutex::new(Client { context, mainloop }),
            modules: Mutex::default(),
            requested_sink: Mutex::default(),
        })
    }

    fn get_sinks(&self) -> Option<Vec<String>> {
        let mut client = self.client.lock().unwrap();
        let existing = Rc::new(RefCell::new([None; 3]));
        let found = existing.clone();
        let failed = Rc::new(Cell::new(false));
        let set_failed = failed.clone();
        let finished = client.run(|context| {
            context
                .introspect()
                .get_sink_info_list(move |result| match result {
                    ListResult::Item(info) => {
                        let index = VIRTUAL_SINKS
                            .iter()
                            .position(|(name, ..)| info.name.as_deref() == Some(*name));
                        if let Some(index) = index {
                            found.borrow_mut()[index] = Some(info.owner_module);
                        }
                    }
                    ListResult::End => {}
                    ListResult::Error => set_failed.set(true),
                })
        });
        if !finished || failed.get() {
            error!("Couldn't get pulseaudio sink info: {}", client.get_error());
            return None;
        }

        let host = client.get_default_sink();
        if host.is_empty() {
            warn!("Couldn't find an active default sink. Continuing with virtual audio only.");
        }
        let mut sinks = vec![host];
        let mut modules = self.modules.lock().unwrap();
        for (index, (name, _, channels)) in VIRTUAL_SINKS.into_iter().enumerate() {
            if let Some(module) = existing.borrow()[index] {
                modules[index] = module;
            } else {
                modules[index] = client.load_virtual_sink(name, channels);
                if modules[index].is_none() {
                    warn!(
                        "Couldn't create virtual sink [{name}]: {}",
                        client.get_error()
                    );
                    continue;
                }
            }
            sinks.push(name.into());
        }
        if sinks.len() != 1 + VIRTUAL_SINKS.len() {
            sinks.truncate(1);
        }
        Some(sinks)
    }

    fn set_sink(&self, sink: &str) -> bool {
        info!("Setting default sink to: [{sink}]");
        let mut client = self.client.lock().unwrap();
        let succeeded = Rc::new(Cell::new(false));
        let set_succeeded = succeeded.clone();
        client.run(|context| {
            context.set_default_sink(sink, move |success| set_succeeded.set(success))
        });
        if !succeeded.get() {
            error!("Couldn't set default-sink [{sink}]: {}", client.get_error());
            return false;
        }
        *self.requested_sink.lock().unwrap() = sink.into();
        true
    }

    /// Captures the configured sink, else the last one set, else the default. The server doesn't
    /// report a default it just switched to yet.
    fn open_microphone(&self, request: &Request) -> Option<Capture> {
        let mut client = self.client.lock().unwrap();
        let mut sink = get_settings().sink;
        if sink.is_empty() {
            sink.clone_from(&self.requested_sink.lock().unwrap());
        }
        if sink.is_empty() {
            sink = client.get_default_sink();
        }
        let monitor = client.get_monitor(&sink);

        let channels = request.mapping.len();
        let spec = Spec {
            format: Format::FLOAT32NE,
            channels: channels as u8,
            rate: SAMPLE_RATE as u32,
        };
        let mut map = Map::default();
        map.set_len(channels as u8);
        for (position, channel) in map.get_mut().iter_mut().zip(request.mapping) {
            *position = *POSITIONS.get(usize::from(*channel))?;
        }
        let samples = request.frame_size * channels;
        let attributes = BufferAttr {
            maxlength: u32::MAX,
            tlength: u32::MAX,
            prebuf: u32::MAX,
            minreq: u32::MAX,
            fragsize: (samples * size_of::<f32>()) as u32,
        };
        Simple::new(
            None,
            "sunshine",
            Direction::Record,
            Some(&monitor),
            "sunshine-record",
            &spec,
            Some(&map),
            Some(&attributes),
        )
        .inspect_err(|e| error!("pa_simple_new() failed: {e}"))
        .ok()
        .map(|stream| Capture { stream, samples })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let client = self.client.get_mut().unwrap();
        for module in self.modules.get_mut().unwrap().iter().flatten() {
            let succeeded = Rc::new(Cell::new(false));
            let set_succeeded = succeeded.clone();
            client.run(|context| {
                context
                    .introspect()
                    .unload_module(*module, move |success| set_succeeded.set(success))
            });
            if !succeeded.get() {
                error!(
                    "Couldn't unload null-sink with index [{module}]: {}",
                    client.get_error()
                );
            }
        }
        client.context.disconnect();
    }
}

pub struct Capture {
    stream: Simple,
    samples: usize,
}

impl Capture {
    fn sample(&mut self) -> Sample {
        let mut frame = vec![0f32; self.samples];
        let bytes = unsafe {
            slice::from_raw_parts_mut(frame.as_mut_ptr().cast::<u8>(), size_of_val(&*frame))
        };
        match self.stream.read(bytes) {
            Ok(()) => Sample::Frame(frame),
            Err(e) => {
                error!("pa_simple_read() failed: {e}");
                Sample::Stop
            }
        }
    }
}
