use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use moonlight_common::LiGetMicroseconds;
use sdl3_sys::everything::*;

use super::{Frame, Renderer};
use crate::stats::VIDEO_STATS;

// Limit the number of queued frames to prevent excessive memory consumption
// if the renderer is blocked for a while. The queued frames must not exceed
// the decoder's buffer pool size to avoid running it out of surfaces.
const MAX_QUEUED_FRAMES: usize = 3;

// The maximum number of frames pacer will ever hold is:
// - 3 frames in the render queue
// - 1 frame removed from the render queue in the process of rendering
// - 1 frame for deferred free
pub const PACER_MAX_OUTSTANDING_FRAMES: i32 = MAX_QUEUED_FRAMES as i32 + 2;

#[derive(Default)]
struct Queue {
    frames: VecDeque<Frame>,
    history: VecDeque<usize>,
    stopping: bool,
}

struct Shared {
    queue: Mutex<Queue>,
    not_empty: Condvar,
    renderer: Arc<dyn Renderer>,
    max_video_fps: i32,
}

// ponytail: macOS has no V-sync source for the pacer (CAMetalDisplayLink paces in the
// Metal renderer), so this is only its render queue; the pacing queue and V-sync thread
// come with the Windows/Wayland V-sync sources
pub struct Pacer {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Pacer {
    pub fn new(renderer: Arc<dyn Renderer>, window: *mut SDL_Window, max_video_fps: i32, enable_pacing: bool) -> Option<Pacer> {
        let display_fps = get_display_refresh_rate(window);
        if enable_pacing {
            info!("Frame pacing: target {display_fps} Hz with {max_video_fps} FPS stream");
        } else {
            info!("Frame pacing disabled: target {display_fps} Hz with {max_video_fps} FPS stream");
        }
        let shared = Arc::new(Shared { queue: Default::default(), not_empty: Condvar::new(), renderer, max_video_fps });
        let thread_shared = shared.clone();
        let thread = std::thread::Builder::new()
            .name("PacerRender".into())
            .spawn(move || run_render_thread(&thread_shared))
            .map_err(|e| error!("Failed to create the render thread: {e}"))
            .ok()?;
        Some(Pacer { shared, thread: Some(thread) })
    }

    pub fn submit_frame(&self, frame: Frame) {
        let dropped = {
            let mut queue = self.shared.queue.lock().unwrap();
            let dropped = (queue.frames.len() == MAX_QUEUED_FRAMES).then(|| queue.frames.pop_front());
            queue.frames.push_back(frame);
            dropped
        };
        self.shared.not_empty.notify_one();
        if dropped.is_some() {
            VIDEO_STATS.lock().unwrap().active.pacer_dropped_frames += 1;
        }
    }
}

impl Drop for Pacer {
    fn drop(&mut self) {
        self.shared.queue.lock().unwrap().stopping = true;
        self.shared.not_empty.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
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
    if !dropped.is_empty() {
        VIDEO_STATS.lock().unwrap().active.pacer_dropped_frames += dropped.len() as u32;
    }
}

pub fn get_display_refresh_rate(window: *mut SDL_Window) -> i32 {
    let mut display = unsafe { SDL_GetDisplayForWindow(window) };
    if display.0 == 0 {
        error!("Failed to get current display: {}", crate::session::get_sdl_error());
        // Assume the primary display if it fails
        display = unsafe { SDL_GetPrimaryDisplay() };
    }
    let fullscreen_mode = unsafe { SDL_GetWindowFullscreenMode(window) };
    // Use the window display mode for full-screen exclusive mode, the current one for windowed and borderless
    let mode = if !fullscreen_mode.is_null() && unsafe { SDL_GetWindowFlags(window) } & SDL_WINDOW_FULLSCREEN != 0 {
        fullscreen_mode
    } else {
        unsafe { SDL_GetCurrentDisplayMode(display) }
    };
    let Some(mode) = (unsafe { mode.as_ref() }) else {
        error!("SDL_GetCurrentDisplayMode() failed: {}", crate::session::get_sdl_error());
        // Assume 60 Hz
        return 60;
    };
    // May be zero if undefined
    if mode.refresh_rate == 0.0 {
        warn!("Refresh rate unknown; assuming 60 Hz");
        return 60;
    }
    mode.refresh_rate.round() as i32
}
