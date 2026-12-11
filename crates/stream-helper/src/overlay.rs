//! Text overlays over the video (performance stats, connection status, quick menu),
//! rendered with the ModeSeven font the C++ client ships

use std::ptr::{NonNull, null_mut};
use std::sync::{Arc, LazyLock, Mutex, RwLock};

use sdl3_sys::everything::*;
use sdl3_ttf_sys::everything::*;

use crate::video::Renderer;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OverlayType {
    Debug,
    StatusUpdate,
    QuickMenu,
}

impl OverlayType {
    pub const ALL: [OverlayType; 3] = [OverlayType::Debug, OverlayType::StatusUpdate, OverlayType::QuickMenu];

    pub fn get_color(self) -> SDL_Color {
        match self {
            OverlayType::Debug => SDL_Color { r: 0xD0, g: 0xD0, b: 0x00, a: 0xFF },
            OverlayType::StatusUpdate => SDL_Color { r: 0xCC, g: 0x00, b: 0x00, a: 0xFF },
            OverlayType::QuickMenu => SDL_Color { r: 0xF0, g: 0xF0, b: 0xF0, a: 0xFF },
        }
    }

    pub fn get_font_size(self) -> i32 {
        match self {
            OverlayType::Debug => 20,
            OverlayType::StatusUpdate => 36,
            OverlayType::QuickMenu => 28,
        }
    }
}

/// ARGB8888 pixels (BGRA in memory)
pub struct Surface {
    pub width: usize,
    pub height: usize,
    pub pitch: usize,
    pub pixels: Vec<u8>,
}

#[derive(Default)]
struct Overlay {
    enabled: bool,
    text: String,
    font: Option<NonNull<TTF_Font>>,
    /// Kept while the overlay is enabled and its text is empty
    surface: Option<Arc<Surface>>,
}

// SAFETY: the fonts are only used under the overlays lock
unsafe impl Send for Overlay {}

static OVERLAYS: LazyLock<Mutex<[Overlay; 3]>> = LazyLock::new(|| {
    if !unsafe { TTF_Init() } {
        warn!("TTF_Init() failed: {}", crate::session::get_sdl_error());
    }
    Default::default()
});

static RENDERER: RwLock<Option<Arc<dyn Renderer>>> = RwLock::new(None);

pub fn is_enabled(kind: OverlayType) -> bool {
    OVERLAYS.lock().unwrap()[kind as usize].enabled
}

/// The text of an enabled overlay
#[cfg(target_os = "macos")]
pub fn get_text(kind: OverlayType) -> Option<String> {
    let overlay = &OVERLAYS.lock().unwrap()[kind as usize];
    overlay.enabled.then(|| overlay.text.clone())
}

pub fn get_surface(kind: OverlayType) -> Option<Arc<Surface>> {
    OVERLAYS.lock().unwrap()[kind as usize].surface.clone()
}

pub fn update_text(kind: OverlayType, text: &str) {
    let enabled = {
        let overlay = &mut OVERLAYS.lock().unwrap()[kind as usize];
        overlay.text = text.into();
        overlay.enabled
    };
    // A disabled overlay already notified the renderer when it was disabled
    if enabled {
        notify_overlay_updated(kind);
    }
}

pub fn set_state(kind: OverlayType, enabled: bool) {
    {
        let overlay = &mut OVERLAYS.lock().unwrap()[kind as usize];
        if overlay.enabled == enabled {
            return;
        }
        overlay.enabled = enabled;
        if !enabled {
            overlay.text.clear();
        }
    }
    notify_overlay_updated(kind);
}

pub fn show_status_update(text: Option<&str>) {
    match text {
        Some(text) => {
            update_text(OverlayType::StatusUpdate, text);
            set_state(OverlayType::StatusUpdate, true);
        }
        None => set_state(OverlayType::StatusUpdate, false),
    }
}

pub fn toggle_performance_overlay() {
    set_state(OverlayType::Debug, !is_enabled(OverlayType::Debug));
}

/// The renderer that draws the overlays, from its first frame to its destruction
pub fn set_renderer(renderer: Option<Arc<dyn Renderer>>) {
    *RENDERER.write().unwrap() = renderer;
    // Overlays changed while there was no renderer were not rendered
    for kind in OverlayType::ALL {
        notify_overlay_updated(kind);
    }
}

fn notify_overlay_updated(kind: OverlayType) {
    let renderer = RENDERER.read().unwrap();
    let Some(renderer) = renderer.as_ref() else { return };
    {
        let overlay = &mut OVERLAYS.lock().unwrap()[kind as usize];
        if !overlay.enabled {
            overlay.surface = None;
        } else {
            let Some(font) = overlay.font.or_else(|| open_font(kind.get_font_size())) else { return };
            overlay.font = Some(font);
            if let Some(surface) = render_text_outlined(font.as_ptr(), &overlay.text, kind.get_color()) {
                overlay.surface = Some(Arc::new(surface));
            }
        }
    }
    renderer.notify_overlay_updated(kind);
}

fn open_font(size: i32) -> Option<NonNull<TTF_Font>> {
    let data = include_bytes!("../../../client/app/ModeSeven.ttf");
    let font = unsafe { TTF_OpenFontIO(SDL_IOFromConstMem(data.as_ptr().cast(), data.len()), true, size as f32) };
    if font.is_null() {
        warn!("TTF_OpenFontIO() failed: {}", crate::session::get_sdl_error());
    }
    NonNull::new(font)
}

fn render_text_outlined(font: *mut TTF_Font, text: &str, color: SDL_Color) -> Option<Surface> {
    if text.is_empty() {
        return None;
    }
    let (outline_width, wrap_width) = (4, 1024);
    unsafe {
        TTF_SetFontOutline(font, outline_width);

        // Verify that the string won't require wrapping (which could cause the outline and the text
        // to diverge due to different wrapping positions).
        let wraps = text.split('\n').filter(|line| !line.is_empty()).any(|line| {
            let mut length = 0;
            TTF_MeasureString(font, line.as_ptr().cast(), line.len(), wrap_width, null_mut(), &mut length) && length < line.len()
        });
        if wraps {
            // If it requires wrapping, render it without the outline
            TTF_SetFontOutline(font, 0);
            let surface = TTF_RenderText_Blended_Wrapped(font, text.as_ptr().cast(), text.len(), color, wrap_width);
            return take_surface(surface);
        }

        // Draw text twice, but outline is a bit bigger
        let outline_color = SDL_Color { r: 0, g: 0, b: 0, a: 255 };
        let outline = TTF_RenderText_Blended_Wrapped(font, text.as_ptr().cast(), text.len(), outline_color, wrap_width);
        TTF_SetFontOutline(font, 0);
        let fill = TTF_RenderText_Blended_Wrapped(font, text.as_ptr().cast(), text.len(), color, wrap_width);
        if !outline.is_null() && !fill.is_null() {
            let dst = SDL_Rect { x: outline_width, y: outline_width, w: (*fill).w, h: (*fill).h };
            SDL_BlitSurface(fill, null_mut(), outline, &dst);
        }
        SDL_DestroySurface(fill);
        take_surface(outline)
    }
}

fn take_surface(surface: *mut SDL_Surface) -> Option<Surface> {
    let s = unsafe { surface.as_ref() }?;
    let (width, height, pitch) = (s.w as usize, s.h as usize, s.pitch as usize);
    let pixels = unsafe { std::slice::from_raw_parts(s.pixels.cast::<u8>(), pitch * height) }.to_vec();
    unsafe { SDL_DestroySurface(surface) };
    Some(Surface { width, height, pitch, pixels })
}
