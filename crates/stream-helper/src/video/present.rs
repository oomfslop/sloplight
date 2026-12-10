use std::ffi::c_int;
use std::ptr::{null, null_mut};

use ffmpeg_sys_next::*;
use moonlight_common::LiGetMicroseconds;
use sdl3_sys::everything::*;

use super::decode::Frame;
use crate::stats::VIDEO_STATS;

// ponytail: SDL renderer texture upload, one copy per frame; the Metal renderer replaces it
pub struct Presenter {
    renderer: *mut SDL_Renderer,
    texture: *mut SDL_Texture,
    texture_key: (SDL_PixelFormat, c_int, c_int, SDL_Colorspace),
    converter: *mut SwsContext,
    converted: *mut AVFrame,
}

impl Presenter {
    pub fn new(window: *mut SDL_Window, vsync: bool) -> Option<Presenter> {
        let renderer = unsafe { SDL_CreateRenderer(window, null()) };
        if renderer.is_null() {
            error!("SDL_CreateRenderer() failed: {}", crate::session::get_sdl_error());
            return None;
        }
        unsafe {
            SDL_SetRenderVSync(renderer, vsync as c_int);
            info!("Renderer '{}' chosen", std::ffi::CStr::from_ptr(SDL_GetRendererName(renderer)).to_string_lossy());
        }
        Some(Presenter {
            renderer,
            texture: null_mut(),
            texture_key: (SDL_PIXELFORMAT_UNKNOWN, 0, 0, SDL_COLORSPACE_UNKNOWN),
            converter: null_mut(),
            converted: unsafe { av_frame_alloc() },
        })
    }

    pub fn render(&mut self, frame: Frame) {
        let start_us = LiGetMicroseconds();
        let pacer_time_us = start_us.saturating_sub(frame.pkt_dts as u64);
        let format = match frame.format {
            f if f == AVPixelFormat::AV_PIX_FMT_NV12 as c_int => SDL_PIXELFORMAT_NV12,
            f if f == AVPixelFormat::AV_PIX_FMT_P010LE as c_int => SDL_PIXELFORMAT_P010,
            f if f == AVPixelFormat::AV_PIX_FMT_YUV420P as c_int || f == AVPixelFormat::AV_PIX_FMT_YUVJ420P as c_int => {
                SDL_PIXELFORMAT_IYUV
            }
            _ => SDL_PIXELFORMAT_UNKNOWN,
        };
        let convert = format == SDL_PIXELFORMAT_UNKNOWN;
        if convert && !self.convert(&frame) {
            return;
        }
        let picture: &AVFrame = if convert { unsafe { &*self.converted } } else { &frame };
        let format = if convert { SDL_PIXELFORMAT_NV12 } else { format };
        let key = (format, picture.width, picture.height, get_colorspace(picture));
        if key != self.texture_key && !self.create_texture(key) {
            return;
        }
        unsafe {
            let updated = if format == SDL_PIXELFORMAT_IYUV {
                SDL_UpdateYUVTexture(
                    self.texture,
                    null(),
                    picture.data[0],
                    picture.linesize[0],
                    picture.data[1],
                    picture.linesize[1],
                    picture.data[2],
                    picture.linesize[2],
                )
            } else {
                SDL_UpdateNVTexture(self.texture, null(), picture.data[0], picture.linesize[0], picture.data[1], picture.linesize[1])
            };
            if !updated {
                warn!("Updating the video texture failed: {}", crate::session::get_sdl_error());
            }
            SDL_SetRenderDrawColor(self.renderer, 0, 0, 0, 255);
            SDL_RenderClear(self.renderer);
            SDL_RenderTexture(self.renderer, self.texture, null(), null());
            SDL_RenderPresent(self.renderer);
        }
        let mut stats = VIDEO_STATS.lock().unwrap();
        stats.active.rendered_frames += 1;
        stats.active.total_pacer_time_us += pacer_time_us;
        stats.active.total_render_time_us += LiGetMicroseconds() - start_us;
    }

    fn convert(&mut self, frame: &Frame) -> bool {
        unsafe {
            self.converter = sws_getCachedContext(
                self.converter,
                frame.width,
                frame.height,
                std::mem::transmute::<c_int, AVPixelFormat>(frame.format),
                frame.width,
                frame.height,
                AVPixelFormat::AV_PIX_FMT_NV12,
                SwsFlags::SWS_BILINEAR as c_int,
                null_mut(),
                null_mut(),
                null(),
            );
            if self.converter.is_null() || self.converted.is_null() {
                return false;
            }
            av_frame_unref(self.converted);
            (*self.converted).format = AVPixelFormat::AV_PIX_FMT_NV12 as c_int;
            (*self.converted).width = frame.width;
            (*self.converted).height = frame.height;
            if sws_scale_frame(self.converter, self.converted, &**frame) < 0 {
                return false;
            }
            av_frame_copy_props(self.converted, &**frame);
            true
        }
    }

    fn create_texture(&mut self, key: (SDL_PixelFormat, c_int, c_int, SDL_Colorspace)) -> bool {
        unsafe {
            SDL_DestroyTexture(self.texture);
            let props = SDL_CreateProperties();
            SDL_SetNumberProperty(props, SDL_PROP_TEXTURE_CREATE_FORMAT_NUMBER, key.0.0 as i64);
            SDL_SetNumberProperty(props, SDL_PROP_TEXTURE_CREATE_ACCESS_NUMBER, SDL_TEXTUREACCESS_STREAMING.0 as i64);
            SDL_SetNumberProperty(props, SDL_PROP_TEXTURE_CREATE_WIDTH_NUMBER, key.1 as i64);
            SDL_SetNumberProperty(props, SDL_PROP_TEXTURE_CREATE_HEIGHT_NUMBER, key.2 as i64);
            SDL_SetNumberProperty(props, SDL_PROP_TEXTURE_CREATE_COLORSPACE_NUMBER, key.3.0 as i64);
            self.texture = SDL_CreateTextureWithProperties(self.renderer, props);
            SDL_DestroyProperties(props);
            if self.texture.is_null() {
                error!("Creating the video texture failed: {}", crate::session::get_sdl_error());
                self.texture_key = (SDL_PIXELFORMAT_UNKNOWN, 0, 0, SDL_COLORSPACE_UNKNOWN);
                return false;
            }
            SDL_SetRenderLogicalPresentation(self.renderer, key.1, key.2, SDL_LOGICAL_PRESENTATION_LETTERBOX);
        }
        self.texture_key = key;
        true
    }
}

impl Drop for Presenter {
    fn drop(&mut self) {
        unsafe {
            SDL_DestroyTexture(self.texture);
            SDL_DestroyRenderer(self.renderer);
            sws_freeContext(self.converter);
            av_frame_free(&mut self.converted);
        }
    }
}

fn get_colorspace(frame: &AVFrame) -> SDL_Colorspace {
    // The stream asks for full range Rec. 601, which hosts leave unmarked
    let full_range = frame.color_range != AVColorRange::AVCOL_RANGE_MPEG;
    match (frame.colorspace, full_range) {
        (AVColorSpace::AVCOL_SPC_BT709, true) => SDL_COLORSPACE_BT709_FULL,
        (AVColorSpace::AVCOL_SPC_BT709, false) => SDL_COLORSPACE_BT709_LIMITED,
        (AVColorSpace::AVCOL_SPC_BT2020_NCL | AVColorSpace::AVCOL_SPC_BT2020_CL, true) => SDL_COLORSPACE_BT2020_FULL,
        (AVColorSpace::AVCOL_SPC_BT2020_NCL | AVColorSpace::AVCOL_SPC_BT2020_CL, false) => SDL_COLORSPACE_BT2020_LIMITED,
        (_, true) => SDL_COLORSPACE_BT601_FULL,
        (_, false) => SDL_COLORSPACE_BT601_LIMITED,
    }
}
