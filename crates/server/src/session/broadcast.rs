//! The sockets and threads all the sessions share while there is any

use std::ffi::c_void;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use log::{debug, error};
use parking_lot::Mutex;

use super::capture::platform;
use super::{control, spawn_shared};
use crate::stream::{self, Frame, Stream};

#[cfg(windows)]
pub use crate::stream::get_video_clock;

/// The queue the captures put their frames in
#[derive(Clone, Copy)]
struct Frames(*mut c_void);

unsafe impl Send for Frames {}

struct Broadcast {
    stream: Arc<Stream>,
    frames: Frames,
    stopping: Arc<AtomicBool>,
    video: JoinHandle<()>,
    control: JoinHandle<()>,
    receive: JoinHandle<()>,
}

/// How many sessions use it, and it while there are any
static BROADCAST: Mutex<(usize, Option<Broadcast>)> = Mutex::new((0, None));

impl Broadcast {
    fn start() -> Result<Broadcast, String> {
        // Before anything can fail: frames of an earlier broadcast must not wait for this one
        let frames = Frames((platform().open_frames)());
        let stream = stream::bind().inspect_err(|_| unsafe {
            (platform().close_frames)(frames.0);
        })?;
        let stopping = Arc::new(AtomicBool::new(false));
        let video = spawn_shared("stream::videoBroadcast", {
            let stream = stream.clone();
            move || {
                let frames = frames;
                (platform().set_thread_priority)(false);
                let context = Arc::as_ptr(&stream).cast_mut().cast();
                unsafe { (platform().run_frames)(frames.0, context, send_frame) };
            }
        });
        let control = spawn_shared("stream::controlBroadcast", {
            let (stream, stopping) = (stream.clone(), stopping.clone());
            move || {
                // This thread handles latency-sensitive control messages
                (platform().set_thread_priority)(true);
                stream.run_control(&mut control::Loop::new(&stream, stopping));
            }
        });
        let receive = spawn_shared("stream::recv", {
            let stream = stream.clone();
            move || stream.receive()
        });
        Ok(Broadcast {
            stream,
            frames,
            stopping,
            video,
            control,
            receive,
        })
    }

    fn stop(self) {
        self.stopping.store(true, Ordering::Release);
        unsafe { (platform().stop_frames)(self.frames.0) };
        self.stream.stop_receiving();
        for (name, thread) in [
            ("listening", self.receive),
            ("video", self.video),
            ("control", self.control),
        ] {
            debug!("Waiting for main {name} thread to end...");
            let _ = thread.join();
        }
        unsafe { (platform().close_frames)(self.frames.0) };
        debug!("All broadcasting threads ended");
    }
}

unsafe extern "C" fn send_frame(context: *mut c_void, channel: usize, frame: *const Frame) -> bool {
    let stream = unsafe { &*context.cast::<Stream>() };
    let sent = std::panic::catch_unwind(AssertUnwindSafe(|| {
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut frame = unsafe { std::ptr::read(frame) };
        let Some(session) = stream.find_session(channel) else {
            return;
        };
        // WGC composition times sit on the virtual display's refresh grid. Place the frame by the
        // game's present cadence now that ETW has had the encode time to deliver those presents.
        #[cfg(windows)]
        if frame.captured != 0 {
            frame.captured += crate::present_timing::refine(frame.now - frame.captured);
        }
        session.send_video(&frame);
    }));
    if sent.is_err() {
        error!("Couldn't send a video frame");
    }
    sent.is_ok()
}

/// A session's use of the broadcast. The last one ends it, so the broadcast's own threads must
/// never drop one.
pub struct BroadcastRef(());

impl BroadcastRef {
    pub fn acquire() -> Result<BroadcastRef, ()> {
        let mut broadcast = BROADCAST.lock();
        if broadcast.1.is_none() {
            broadcast.1 = Some(Broadcast::start().map_err(|e| error!("{e}"))?);
        }
        broadcast.0 += 1;
        Ok(BroadcastRef(()))
    }

    pub fn stream(&self) -> Arc<Stream> {
        BROADCAST.lock().1.as_ref().unwrap().stream.clone()
    }
}

impl Drop for BroadcastRef {
    fn drop(&mut self) {
        let mut broadcast = BROADCAST.lock();
        broadcast.0 -= 1;
        if broadcast.0 == 0
            && let Some(broadcast) = broadcast.1.take()
        {
            broadcast.stop();
        }
    }
}
