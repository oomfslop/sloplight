//! The connection to the server and what it asks for

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use helper_ipc::pipe::{Pipe, open_client};
use helper_ipc::wgc::{
    ACK, Config, FLAG_HIDE_CURSOR, Handshake, Message, UPDATE_ADMISSION_FPS, UPDATE_CURSOR_VISIBLE,
    Update,
};
use log::{debug, error, info, warn};

/// What the server changes during the capture
pub struct Control {
    pub cursor_visible: AtomicBool,
    pub admission_fps: AtomicI32,
    /// Changes with each new admission rate
    pub admission_generation: AtomicU32,
}

fn is_pipe_name(name: &str) -> bool {
    name.len() == 38
        && name.bytes().enumerate().all(|(i, c)| match i {
            0 => c == b'{',
            37 => c == b'}',
            9 | 14 | 19 | 24 => c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// Opens the control pipe, then the data pipe it names; the control pipe serves without one
pub fn connect(name: &str) -> Option<Pipe> {
    let control = Pipe::new(open_client(name, Duration::from_millis(500))?, true);
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut received = Vec::new();
    let handshake = loop {
        if let Some(handshake) = Handshake::read(&received) {
            break handshake;
        }
        let mut buffer = [0u8; size_of::<Handshake>()];
        match control.receive(&mut buffer[received.len()..], 200) {
            None if Instant::now() < deadline => {}
            Some(Ok(count)) if count > 0 => {
                let start = received.len();
                received.extend_from_slice(&buffer[start..start + count]);
            }
            _ => {
                error!("Pipe error during handshake message receive");
                return None;
            }
        }
    };
    let length = handshake.pipe_name.iter().position(|&c| c == 0);
    let data = String::from_utf16_lossy(&handshake.pipe_name[..length.unwrap_or(0)]);
    if !is_pipe_name(&data) {
        error!("Anonymous handshake: rejected malformed data-pipe name.");
        return None;
    }
    if !control.send(&[ACK], 5000) {
        error!("Failed to send handshake ACK to server");
        return None;
    }
    debug!("Anonymous handshake: client sent ACK");
    match open_client(&data, Duration::from_secs(5)) {
        Some(data) => Some(Pipe::new(data, true)),
        None => {
            warn!("Anonymous handshake: failed to connect to data pipe; using control pipe.");
            Some(control)
        }
    }
}

fn apply_update(control: &Control, update: Update) {
    match (update.kind, update.value) {
        (UPDATE_CURSOR_VISIBLE, visible @ 0..=1) => {
            control
                .cursor_visible
                .store(visible != 0, Ordering::Release);
        }
        (UPDATE_ADMISSION_FPS, fps @ 1..) => {
            control.admission_fps.store(fps, Ordering::Release);
            control.admission_generation.fetch_add(1, Ordering::AcqRel);
            info!("WGC activity admission updated to {fps}fps");
        }
        _ => warn!("Ignoring invalid WGC control update"),
    }
}

/// Receives the config, then updates until the pipe breaks. They arrive as a byte stream.
fn receive(pipe: &Pipe, control: &Control, configs: Sender<Config>) {
    let mut configs = Some(configs);
    let mut received = Vec::new();
    let mut buffer = [0u8; 256];
    loop {
        match pipe.receive(&mut buffer, 1000) {
            None => continue,
            Some(Ok(count)) if count > 0 => received.extend_from_slice(&buffer[..count]),
            Some(_) => return pipe.disconnect(),
        }
        if configs.is_some()
            && let Some(config) = Config::read(&received)
        {
            received.drain(..size_of::<Config>());
            let visible = config.flags & FLAG_HIDE_CURSOR == 0;
            control.cursor_visible.store(visible, Ordering::Release);
            control
                .admission_fps
                .store(config.admission_fps, Ordering::Release);
            let _ = configs.take().unwrap().send(config);
        }
        while configs.is_none()
            && let Some(update) = Update::read(&received)
        {
            received.drain(..size_of::<Update>());
            apply_update(control, update);
        }
    }
}

pub fn start_receiving(pipe: &Arc<Pipe>) -> (Arc<Control>, Receiver<Config>, JoinHandle<()>) {
    let control = Arc::new(Control {
        cursor_visible: AtomicBool::new(true),
        admission_fps: AtomicI32::new(0),
        admission_generation: AtomicU32::new(0),
    });
    let (sender, receiver) = channel();
    let (pipe, shared) = (pipe.clone(), control.clone());
    let thread = std::thread::spawn(move || receive(&pipe, &shared, sender));
    (control, receiver, thread)
}
