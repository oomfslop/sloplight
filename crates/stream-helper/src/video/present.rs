use moonlight_common::*;
use sdl3_sys::everything::{SDL_DisplayID, SDL_Window};

use super::DecoderParams;
use super::decode::{ACTIVE_VIDEO, DECODER, choose_decoder};
use crate::config::Settings;

/// The stream's decoder and renderer (C++'s video decoder). Created on the main
/// thread, which recreates it to follow anything the renderer can't.
pub struct Presenter {
    active_video: (i32, i32, i32, i32),
}

impl Presenter {
    pub fn new(window: *mut SDL_Window, vsync: bool, settings: &Settings) -> Option<Presenter> {
        let active_video = *ACTIVE_VIDEO.lock().unwrap();
        let (video_format, width, height, frame_rate) = active_video;
        let mut decoder = DECODER.lock().unwrap();
        *decoder = None;
        *decoder = choose_decoder(&DecoderParams {
            window,
            vds: settings.video_decoder_selection,
            renderer: settings.renderer_selection,
            video_format,
            width,
            height,
            frame_rate,
            enable_vsync: vsync,
            enable_frame_pacing: vsync && settings.frame_pacing,
            test_only: false,
        });
        // Set HDR mode. We may miss the callback if we're in the middle
        // of recreating our decoder at the time the HDR transition happens.
        decoder.as_ref()?.set_hdr_mode(LiGetCurrentHostDisplayHdrMode());
        Some(Presenter { active_video })
    }

    /// Whether the renderer followed the window's new pixel size or display; if not, it needs recreation
    pub fn notify_window_changed(&self, size: Option<(i32, i32)>, display: Option<SDL_DisplayID>) -> bool {
        DECODER.lock().unwrap().as_ref().is_some_and(|decoder| decoder.notify_window_changed(size, display))
    }

    /// A suspended presenter pulls no frames, so the connection can restart under it.
    /// Resuming after a connection with different video asks for a new presenter.
    pub fn set_stream_suspended(&self, suspended: bool) {
        let mut decoder = DECODER.lock().unwrap();
        let Some(decoder) = decoder.as_mut() else { return };
        if !suspended && *ACTIVE_VIDEO.lock().unwrap() != self.active_video {
            super::push_render_device_reset();
            return;
        }
        decoder.set_stream_suspended(suspended);
        if !suspended {
            decoder.set_hdr_mode(LiGetCurrentHostDisplayHdrMode());
        }
    }
}

impl Drop for Presenter {
    fn drop(&mut self) {
        super::decode::destroy_decoder();
    }
}
