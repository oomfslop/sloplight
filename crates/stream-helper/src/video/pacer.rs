use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
#[cfg(windows)]
use std::{sync::MutexGuard, time::Duration};

use moonlight_common::LiGetMicroseconds;
use sdl3_sys::everything::*;

use super::{Frame, Renderer};
use crate::stats::VIDEO_STATS;

// Limit the number of queued frames to prevent excessive memory consumption
// if the renderer is blocked for a while. The queued frames must not exceed
// the decoder's buffer pool size to avoid running it out of surfaces.
const MAX_QUEUED_FRAMES: usize = 3;

// The maximum number of frames pacer will ever hold is:
// - 3 frames in the pacing or render queue
// - 1 frame removed from the render queue in the process of rendering
// - 1 frame for deferred free
pub const PACER_MAX_OUTSTANDING_FRAMES: i32 = MAX_QUEUED_FRAMES as i32 + 2;

#[derive(Default)]
struct Queue {
    /// Frames waiting for their V-sync, if there is a V-sync source
    #[cfg(windows)]
    pacing_frames: VecDeque<Frame>,
    #[cfg(windows)]
    pacing_history: VecDeque<usize>,
    frames: VecDeque<Frame>,
    history: VecDeque<usize>,
    stopping: bool,
}

struct Shared {
    queue: Mutex<Queue>,
    not_empty: Condvar,
    #[cfg(windows)]
    pacing_not_empty: Condvar,
    renderer: Arc<dyn Renderer>,
    max_video_fps: i32,
}

pub struct Pacer {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    // CAMetalDisplayLink paces in the Metal renderer, so macOS needs no V-sync source here
    #[cfg(windows)]
    vsync_thread: Option<JoinHandle<()>>,
}

impl Pacer {
    pub fn new(renderer: Arc<dyn Renderer>, window: *mut SDL_Window, max_video_fps: i32, enable_pacing: bool) -> Option<Pacer> {
        let display_fps = crate::display::get_display_refresh_rate(window);
        if enable_pacing {
            info!("Frame pacing: target {display_fps} Hz with {max_video_fps} FPS stream");
        } else {
            info!("Frame pacing disabled: target {display_fps} Hz with {max_video_fps} FPS stream");
        }
        let shared = Arc::new(Shared {
            queue: Default::default(),
            not_empty: Condvar::new(),
            #[cfg(windows)]
            pacing_not_empty: Condvar::new(),
            renderer,
            max_video_fps,
        });
        let thread_shared = shared.clone();
        let thread = std::thread::Builder::new()
            .name("PacerRender".into())
            .spawn(move || run_render_thread(&thread_shared))
            .map_err(|e| error!("Failed to create the render thread: {e}"))
            .ok()?;
        crate::overlay::set_renderer(Some(shared.renderer.clone()));
        #[cfg(windows)]
        let vsync_thread = enable_pacing.then(|| {
            let shared = shared.clone();
            let source = super::vsync::VsyncSource::new(window);
            let spawned = std::thread::Builder::new().name("PacerVsync".into()).spawn(move || run_vsync_thread(&shared, source, display_fps));
            spawned.map_err(|e| error!("Failed to create the V-sync thread: {e}")).ok()
        });
        Some(Pacer {
            shared,
            thread: Some(thread),
            #[cfg(windows)]
            vsync_thread: vsync_thread.flatten(),
        })
    }

    pub fn submit_frame(&self, frame: Frame) {
        let mut queue = self.shared.queue.lock().unwrap();
        #[cfg(windows)]
        if self.vsync_thread.is_some() {
            let dropped = enqueue_frame(&mut queue.pacing_frames, frame);
            drop(queue);
            self.shared.pacing_not_empty.notify_one();
            count_dropped_frames(dropped);
            return;
        }
        let dropped = enqueue_frame(&mut queue.frames, frame);
        drop(queue);
        self.shared.not_empty.notify_one();
        count_dropped_frames(dropped);
    }
}

impl Drop for Pacer {
    fn drop(&mut self) {
        crate::overlay::set_renderer(None);
        self.shared.queue.lock().unwrap().stopping = true;
        #[cfg(windows)]
        {
            self.shared.pacing_not_empty.notify_all();
            if let Some(thread) = self.vsync_thread.take() {
                let _ = thread.join();
            }
        }
        self.shared.not_empty.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Returns the frame that had to make room
fn enqueue_frame(frames: &mut VecDeque<Frame>, frame: Frame) -> Option<Frame> {
    let dropped = if frames.len() == MAX_QUEUED_FRAMES { frames.pop_front() } else { None };
    frames.push_back(frame);
    dropped
}

fn count_dropped_frames(frames: impl IntoIterator<Item = Frame>) {
    let count = frames.into_iter().count() as u32;
    if count != 0 {
        VIDEO_STATS.lock().unwrap().active.pacer_dropped_frames += count;
    }
}

#[cfg(windows)]
fn run_vsync_thread(shared: &Shared, mut source: super::vsync::VsyncSource, display_fps: i32) {
    unsafe { SDL_SetCurrentThreadPriority(SDL_THREAD_PRIORITY_TIME_CRITICAL) };
    let frame_time = Duration::from_millis(1000 / display_fps as u64);
    loop {
        if !source.wait_for_vsync() {
            // Fall back to a fixed delay if the VSync source fails
            let queue = shared.queue.lock().unwrap();
            let _ = shared.pacing_not_empty.wait_timeout_while(queue, frame_time, |q| !q.stopping).unwrap();
        }
        let queue = shared.queue.lock().unwrap();
        if queue.stopping {
            return;
        }
        handle_vsync(shared, queue, display_fps, frame_time);
    }
}

#[cfg(windows)]
fn handle_vsync(shared: &Shared, mut queue: MutexGuard<Queue>, display_fps: i32, frame_time: Duration) {
    // We may be woken up slightly late so don't go all the way
    // up to the next V-sync since we may accidentally step into
    // the next V-sync period. It also takes some amount of time
    // to do the render itself, so we can't render right before
    // V-sync happens.
    const TIMER_SLACK: Duration = Duration::from_millis(3);

    // If the queue length history entries are large, be strict
    // about dropping excess frames.
    let mut frame_drop_target = 1;
    // If we may get more frames per second than we can display, use
    // frame history to drop frames only if consistently above the
    // one queued frame mark.
    if shared.max_video_fps >= display_fps {
        if queue.pacing_history.iter().any(|&len| len <= 1) {
            // Be lenient as long as the queue length
            // resolves before the end of frame history
            frame_drop_target = 3;
        }
        // Keep a rolling 500 ms window of pacing queue history
        if queue.pacing_history.len() >= (display_fps / 2) as usize {
            queue.pacing_history.pop_front();
        }
        let len = queue.pacing_frames.len();
        queue.pacing_history.push_back(len);
    }
    // Catch up if we're several frames ahead
    let excess = queue.pacing_frames.len().saturating_sub(frame_drop_target);
    let mut dropped: Vec<Frame> = queue.pacing_frames.drain(..excess).collect();

    // Wait for a frame to arrive or our V-sync timeout to expire
    let timeout = frame_time.saturating_sub(TIMER_SLACK).max(Duration::from_millis(1));
    let (mut queue, _) =
        shared.pacing_not_empty.wait_timeout_while(queue, timeout, |q| !q.stopping && q.pacing_frames.is_empty()).unwrap();
    if !queue.stopping
        && let Some(frame) = queue.pacing_frames.pop_front()
    {
        dropped.extend(enqueue_frame(&mut queue.frames, frame));
        shared.not_empty.notify_one();
    }
    drop(queue);
    count_dropped_frames(dropped);
}

fn run_render_thread(shared: &Shared) {
    if !unsafe { SDL_SetCurrentThreadPriority(SDL_THREAD_PRIORITY_HIGH) } {
        warn!("Unable to set render thread to high priority: {}", crate::session::get_sdl_error());
    }
    let mut deferred_free = None;
    loop {
        // Wait for the renderer to be ready for the next frame
        shared.renderer.wait_to_render();
        let frame = {
            let queue = shared.queue.lock().unwrap();
            let mut queue = shared.not_empty.wait_while(queue, |q| !q.stopping && q.frames.is_empty()).unwrap();
            if queue.stopping {
                break;
            }
            queue.frames.pop_front().unwrap()
        };
        render_frame(shared, frame, &mut deferred_free);
    }
}

fn render_frame(shared: &Shared, mut frame: Frame, deferred_free: &mut Option<Frame>) {
    // Count time spent in Pacer's queues
    let before_render = LiGetMicroseconds();
    let pacer_time_us = before_render.saturating_sub(frame.pkt_dts as u64);
    shared.renderer.render_frame(&mut frame);
    let after_render = LiGetMicroseconds();
    {
        let mut stats = VIDEO_STATS.lock().unwrap();
        stats.active.total_pacer_time_us += pacer_time_us;
        stats.active.total_render_time_us += after_render - before_render;
        stats.active.rendered_frames += 1;
    }

    // Wait until after next frame to free this one to ensure the GPU
    // doesn't stall or read garbage if the backing buffer gets returned
    // to the pool and the decoder tries to write a new frame into it
    *deferred_free = Some(frame);

    // Drop frames if we have too many queued up for a while
    let mut queue = shared.queue.lock().unwrap();
    // Be lenient as long as the queue length resolves before the end of frame history
    let frame_drop_target = if queue.history.contains(&0) { 2 } else { 0 };
    // Keep a rolling 500 ms window of render queue history
    if queue.history.len() == (shared.max_video_fps / 2) as usize {
        queue.history.pop_front();
    }
    let len = queue.frames.len();
    queue.history.push_back(len);
    // Catch up if we're several frames ahead
    let dropped: Vec<Frame> = queue.frames.drain(..len.saturating_sub(frame_drop_target)).collect();
    drop(queue);
    count_dropped_frames(dropped);
}
