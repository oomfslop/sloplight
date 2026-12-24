//! The sockets and threads all the sessions share while there is any

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
#[cfg(windows)]
use std::time::Duration;

use log::{debug, error};
use parking_lot::Mutex;

use super::{control, spawn_shared};
use crate::stream::{self, Stream};
use crate::video;

#[cfg(windows)]
pub use crate::stream::get_video_clock;

struct Broadcast {
    stream: Arc<Stream>,
    stopping: Arc<AtomicBool>,
    video: JoinHandle<()>,
    control: JoinHandle<()>,
    receive: JoinHandle<()>,
}

/// How many sessions use it, and it while there are any
static BROADCAST: Mutex<(usize, Option<Broadcast>)> = Mutex::new((0, None));

impl Broadcast {
    fn start() -> Result<Broadcast, String> {
        let stream = stream::bind()?;
        let stopping = Arc::new(AtomicBool::new(false));
        let video = spawn_shared("stream::videoBroadcast", {
            let stream = stream.clone();
            move || send_frames(&stream)
        });
        let control = spawn_shared("stream::controlBroadcast", {
            let (stream, stopping) = (stream.clone(), stopping.clone());
            move || {
                // This thread handles latency-sensitive control messages
                video::set_thread_priority(true);
                stream.run_control(&mut control::Loop::new(&stream, stopping));
            }
        });
        let receive = spawn_shared("stream::recv", {
            let stream = stream.clone();
            move || stream.receive()
        });
        Ok(Broadcast {
            stream,
            stopping,
            video,
            control,
            receive,
        })
    }

    fn stop(self) {
        self.stopping.store(true, Ordering::Release);
        self.stream.frames.stop();
        self.stream.stop_receiving();
        for (name, thread) in [
            ("listening", self.receive),
            ("video", self.video),
            ("control", self.control),
        ] {
            debug!("Waiting for main {name} thread to end...");
            let _ = thread.join();
        }
        debug!("All broadcasting threads ended");
    }
}

fn send_frames(stream: &Stream) {
    video::set_thread_priority(false);
    while let Some(frame) = stream.frames.pop() {
        let Some(session) = stream.find_session(frame.channel) else {
            continue;
        };
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut packet = frame.packet;
        // WGC composition times sit on the virtual display's refresh grid. Place the frame by the
        // game's present cadence now that ETW has had the encode time to deliver those presents.
        #[cfg(windows)]
        if let Some(captured) = &mut packet.captured_at {
            let correction = crate::present_timing::refine(captured.elapsed().as_nanos() as i64);
            let distance = Duration::from_nanos(correction.unsigned_abs());
            if correction >= 0 {
                *captured += distance;
            } else {
                *captured = captured.checked_sub(distance).unwrap_or(*captured);
            }
        }
        session.send_video(&packet, frame.enqueued);
    }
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
