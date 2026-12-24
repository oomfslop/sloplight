//! Keeps parts of a captured desk atlas at the pixels of an earlier frame, applied to each frame
//! right after it is captured:
//!
//! - A window's cells while the window is not as the layout says (another size, or hidden). DWM
//!   draws a window's thumbnail as the window is at the composition, and that can be ahead of the
//!   layout the frame carries: a menu that closes or is reused for another menu shows DWM's
//!   placeholder (a gradient with the app's icon) or the window at another size for a frame or
//!   two before the next layout says so. Its cells keep their last pixels that matched the layout
//!   instead, so every frame is exactly its layout.
//! - Windows in the background at a lower frame rate: their cells take the current pixels only
//!   every so often. The encoder spends next to nothing on pixels that did not change, so a
//!   window at a quarter of the rate costs about a quarter of the bits. A region that held back a
//!   change asks the atlas for one more frame when it is due, so the last change of a window that
//!   then stops is always shown.
//!
//! Each frame is matched to its own layout by the number it carries (read back from the captured
//! frame: 256 pixels).

use std::collections::{BTreeMap, VecDeque};
use std::ffi::{c_int, c_void};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::Serialize;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8X8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
};
use windows::core::Interface;

use super::atlas::request_frame;
use super::window::{Window, get_height, get_width, to_bounds};
use crate::WriteBytes;

/// The layout number in the atlas's bottom rows: 16 blocks, white for a set bit, 12 bits of
/// number and a 4-bit check (the inverted bit count: an all-black row never checks)
pub const MARKER_ROWS: i32 = 8;
pub const MARKER_BLOCK: i32 = 16;
const MARKER_WIDTH: u32 = MARKER_BLOCK as u32 * 16;

pub fn encode_marker(seq: u16) -> u16 {
    let seq = seq & 0xfff;
    seq | (!(seq.count_ones() as u16) & 0xf) << 12
}

#[derive(Clone)]
pub struct Region {
    /// In the atlas (monitor-relative pixels)
    pub rect: RECT,
    /// 1, or 2, 4, 8: that fraction of the frame rate
    pub divisor: i32,
    pub window: Window,
    /// The window's frame size in the layout
    pub size: (i32, i32),
    /// A window the user is not working in (not focused, nor its dialogs and menus)
    pub background: bool,
}

/// A cell with one window's picture at one size
type Key = (Window, [i32; 4], (i32, i32));

impl Region {
    fn get_key(&self) -> Key {
        (self.window, to_bounds(&self.rect), self.size)
    }
}

/// The atlas display and what it shows
struct Shown {
    monitor: RECT,
    /// The last few layouts by number, newest last
    layouts: VecDeque<(u16, Arc<[Region]>)>,
    atlas: Window,
}

/// Diagnostics of the captured frames
#[derive(Clone, Default, Serialize)]
pub struct Stats {
    frames: u64,
    /// Frames of the atlas
    matched: u64,
    /// Frames whose layout was known
    known: u64,
    /// Regions held back
    held: u64,
    /// Regions refreshed (lower rates)
    refreshed: u64,
    /// Regions held because their window was not as laid out
    unlike: u64,
    /// Frames left without a number (such a window had no earlier pixels)
    unnumbered: u64,
    /// The last frame's display
    rect: [i32; 4],
    fps: i32,
    regions: usize,
    seq: i32,
}

struct State {
    shown: Option<Shown>,
    /// Added to the quantizer in background windows' cells
    background_qp: i32,
    /// When each background cell was placed
    placed: BTreeMap<Key, Instant>,
    stats: Stats,
}

static STATE: Mutex<State> = Mutex::new(State {
    shown: None,
    background_qp: 0,
    placed: BTreeMap::new(),
    stats: Stats {
        frames: 0,
        matched: 0,
        known: 0,
        held: 0,
        refreshed: 0,
        unlike: 0,
        unnumbered: 0,
        rect: [0; 4],
        fps: 0,
        regions: 0,
        seq: -1,
    },
});

/// The pixels kept, on one capture device
struct Held {
    /// Only compared; the textures keep the device alive
    device: *mut c_void,
    desc: D3D11_TEXTURE2D_DESC,
    texture: ID3D11Texture2D,
    /// Staging: the layout number's row, read back
    marker: Option<ID3D11Texture2D>,
    /// The number's rows, all black: a frame that carries no number
    black: Option<ID3D11Texture2D>,
    /// When the cells in the texture were taken
    cells: BTreeMap<Key, Instant>,
}

// D3D11 devices and their resources are free-threaded, the immediate context is the caller's
unsafe impl Send for Held {}

/// One capture at a time uses it (backends can overlap while one is rebuilt)
static HELD: Mutex<Option<Held>> = Mutex::new(None);

/// The regions of the atlas covering `monitor` in its layout `seq`, set before a frame can carry
/// that number (the last few layouts are kept: a frame is matched to its own)
pub fn set_layout(atlas: Window, monitor: RECT, seq: u16, regions: Vec<Region>) {
    let mut state = STATE.lock();
    let shown = state.shown.get_or_insert_with(|| Shown {
        monitor,
        layouts: VecDeque::new(),
        atlas,
    });
    if shown.monitor != monitor {
        shown.layouts.clear();
    }
    shown.monitor = monitor;
    shown.atlas = atlas;
    shown.layouts.retain(|(other, _)| *other != seq);
    shown.layouts.push_back((seq, regions.into()));
    while shown.layouts.len() > 8 {
        shown.layouts.pop_front();
    }
}

/// Forgets the layouts of this atlas
pub fn clear(atlas: Window) {
    {
        let mut state = STATE.lock();
        if state
            .shown
            .as_ref()
            .is_none_or(|shown| shown.atlas != atlas)
        {
            return;
        }
        state.shown = None;
        state.background_qp = 0;
    }
    *HELD.lock() = None;
}

/// Background windows at lower quality: the encoder adds this to the quantizer in their cells
pub fn set_background_qp(delta: i32) {
    STATE.lock().background_qp = delta.clamp(0, 20);
}

pub fn get_stats() -> Stats {
    STATE.lock().stats.clone()
}

/// Passes the newest layout's background cells (x, y, w, h, qp delta as 32-bit integers) for the
/// encoder; returns a number that changes when they do
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_desk_get_background_cells(
    context: *mut c_void,
    write: WriteBytes,
) -> u64 {
    let mut cells: Vec<i32> = Vec::new();
    let mut hash = 1469598103934665603u64;
    let mut mix = |value: i32| hash = (hash ^ value as u64).wrapping_mul(1099511628211);
    {
        let mut state = STATE.lock();
        let State {
            shown,
            background_qp,
            placed,
            ..
        } = &mut *state;
        let layout = shown.as_ref().and_then(|shown| shown.layouts.back());
        let Some((_, regions)) = layout.filter(|_| *background_qp > 0) else {
            return 0;
        };
        mix(*background_qp);
        // A cell just placed (a window moved across one behind it uncovers new
        // parts, which go in new cells) is coded at the usual quality first:
        // its content did not change, it only has to arrive sharp. Lower
        // quality is for what changes in it later.
        let now = Instant::now();
        placed.retain(|key, _| regions.iter().any(|region| region.get_key() == *key));
        for region in regions.iter().filter(|region| region.background) {
            let since = *placed.entry(region.get_key()).or_insert(now);
            if now - since < Duration::from_millis(1500) {
                // The hash changes again when it stops being new
                mix(-1);
                continue;
            }
            let [x, y, w, h] = to_bounds(&region.rect);
            let cell = [x, y, w, h, *background_qp];
            cell.into_iter().for_each(&mut mix);
            cells.extend(cell);
        }
    }
    unsafe { write(context, cells.as_ptr().cast(), size_of_val(&cells[..])) };
    hash
}

/// The capture thread: `texture` is the frame just captured of the display at (x, y) w x h
/// (virtual screen), at `fps`. The COM pointers are borrowed for the call.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_desk_hold_frame(
    device: *mut c_void,
    context: *mut c_void,
    texture: *mut c_void,
    x: c_int,
    y: c_int,
    w: c_int,
    h: c_int,
    fps: c_int,
) {
    let (layouts, atlas) = {
        let mut state = STATE.lock();
        let State { shown, stats, .. } = &mut *state;
        stats.frames += 1;
        stats.rect = [x, y, w, h];
        stats.fps = fps;
        let Some(shown) = shown
            .as_ref()
            .filter(|shown| to_bounds(&shown.monitor) == [x, y, w, h])
        else {
            return;
        };
        stats.matched += 1;
        (shown.layouts.clone(), shown.atlas)
    };
    let (Some(device), Some(context), Some(texture)) = (unsafe {
        (
            ID3D11Device::from_raw_borrowed(&device),
            ID3D11DeviceContext::from_raw_borrowed(&context),
            ID3D11Texture2D::from_raw_borrowed(&texture),
        )
    }) else {
        return;
    };
    let Some((newest, _)) = layouts.back().filter(|_| fps > 0) else {
        return;
    };
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { texture.GetDesc(&mut desc) };
    let mut slot = HELD.lock();
    // A new capture device (the backend was rebuilt): textures of its own
    if slot.as_ref().is_some_and(|held| {
        held.device != device.as_raw()
            || (held.desc.Width, held.desc.Height, held.desc.Format)
                != (desc.Width, desc.Height, desc.Format)
    }) {
        *slot = None;
    }
    if slot.is_none() {
        *slot = Held::create(device, desc);
    }
    let Some(held) = slot.as_mut() else {
        return;
    };

    // The frame's own layout (a frame composed while the pictures change
    // carries none, and is not drawn); a format the number cannot be read
    // from: the newest
    let seq = match &held.marker {
        Some(marker) => read_seq(context, marker, texture, &desc),
        None => Some(*newest),
    };
    let regions = layouts
        .iter()
        .find(|(number, _)| Some(*number) == seq)
        .map(|(_, regions)| regions);
    {
        let stats = &mut STATE.lock().stats;
        stats.seq = seq.map_or(-1, i32::from);
        if let Some(regions) = regions {
            stats.known += 1;
            stats.regions = regions.len();
        }
    }
    let Some(regions) = regions else {
        return;
    };
    if let Some(delay) = held.apply(context, texture, regions, fps) {
        // Something was held back: a frame when it is due, in case nothing else
        // changes by then
        request_frame(atlas, delay.as_millis() as u32 + 1);
    }
}

/// The layout number the frame carries
fn read_seq(
    context: &ID3D11DeviceContext,
    marker: &ID3D11Texture2D,
    texture: &ID3D11Texture2D,
    desc: &D3D11_TEXTURE2D_DESC,
) -> Option<u16> {
    let top = desc.Height.checked_sub(MARKER_ROWS as u32 / 2)?;
    let row = D3D11_BOX {
        left: 0,
        top,
        front: 0,
        right: MARKER_WIDTH,
        bottom: top + 1,
        back: 1,
    };
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    let code = unsafe {
        context.CopySubresourceRegion(marker, 0, 0, 0, 0, texture, 0, Some(&row));
        context
            .Map(marker, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .ok()?;
        let pixels =
            std::slice::from_raw_parts(mapped.pData.cast::<u8>(), MARKER_WIDTH as usize * 4);
        // Green: the same byte in BGRA and RGBA
        let code = pixels
            .as_chunks::<{ MARKER_BLOCK as usize * 4 }>()
            .0
            .iter()
            .enumerate()
            .filter(|(_, block)| block[MARKER_BLOCK as usize / 2 * 4 + 1] > 128)
            .fold(0u16, |code, (bit, _)| code | 1 << bit);
        context.Unmap(marker, 0);
        code
    };
    let seq = code & 0xfff;
    (encode_marker(seq) == code).then_some(seq)
}

/// Whether the window is as the layout says. DWM drew the frame's thumbnails from the window as
/// it is now, or from a state before it.
fn is_as_laid_out(region: &Region) -> bool {
    let window = region.window;
    let size = window
        .get_dwm_frame()
        .or_else(|| window.get_rect())
        .map(|frame| (get_width(&frame), get_height(&frame)));
    size == Some(region.size)
        && window.is_visible()
        && !window.is_minimized()
        && !window.is_cloaked()
}

/// A window's cells, which always show the same moment: held all or none, refreshed all at once
#[derive(Default)]
struct WindowCells<'a> {
    cells: Vec<(&'a Region, D3D11_BOX)>,
    /// A cell has no pixels yet
    missing: bool,
    /// A cell is due for current pixels
    due: bool,
}

impl Held {
    fn create(device: &ID3D11Device, desc: D3D11_TEXTURE2D_DESC) -> Option<Self> {
        let create = |desc: &D3D11_TEXTURE2D_DESC, data: Option<&D3D11_SUBRESOURCE_DATA>| {
            let mut texture = None;
            unsafe {
                device.CreateTexture2D(desc, data.map(std::ptr::from_ref), Some(&mut texture))
            }
            .ok()?;
            texture
        };
        let plain = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: 0,
            CPUAccessFlags: 0,
            MiscFlags: 0,
            MipLevels: 1,
            ArraySize: 1,
            ..desc
        };
        let texture = create(&plain, None)?;
        let (mut marker, mut black) = (None, None);
        if [
            DXGI_FORMAT_B8G8R8A8_UNORM,
            DXGI_FORMAT_R8G8B8A8_UNORM,
            DXGI_FORMAT_B8G8R8X8_UNORM,
        ]
        .contains(&desc.Format)
            && desc.Width >= MARKER_WIDTH
            && desc.Height >= MARKER_ROWS as u32
        {
            let row = D3D11_TEXTURE2D_DESC {
                Width: MARKER_WIDTH,
                Height: 1,
                Usage: D3D11_USAGE_STAGING,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..plain
            };
            marker = create(&row, None);
            // Zero is black in the 8-bit formats
            let zeros = vec![0u8; MARKER_WIDTH as usize * MARKER_ROWS as usize * 4];
            let data = D3D11_SUBRESOURCE_DATA {
                pSysMem: zeros.as_ptr().cast(),
                SysMemPitch: MARKER_WIDTH * 4,
                SysMemSlicePitch: 0,
            };
            let rows = D3D11_TEXTURE2D_DESC {
                Width: MARKER_WIDTH,
                Height: MARKER_ROWS as u32,
                ..plain
            };
            black = create(&rows, Some(&data));
        }
        Some(Self {
            device: device.as_raw(),
            desc,
            texture,
            marker,
            black,
            cells: BTreeMap::new(),
        })
    }

    /// Takes the frame's cells that are due and puts earlier pixels in the others; how long until
    /// one held back is due
    fn apply(
        &mut self,
        context: &ID3D11DeviceContext,
        frame: &ID3D11Texture2D,
        regions: &[Region],
        fps: i32,
    ) -> Option<Duration> {
        // A window not in this frame's layout loses its pixels: shown again
        // (a menu reusing its window), it starts over from what it shows then
        self.cells
            .retain(|(window, ..), _| regions.iter().any(|region| region.window == *window));

        let now = Instant::now();
        // Due a little early rather than a frame late (frames are not exactly periodic)
        let get_interval = |region: &Region| {
            Duration::from_secs_f64((f64::from(region.divisor.max(1)) - 0.5) / f64::from(fps))
        };
        let (width, height) = (self.desc.Width as i32, self.desc.Height as i32);
        let mut windows = BTreeMap::<Window, WindowCells>::new();
        for region in regions {
            let area = D3D11_BOX {
                left: region.rect.left.clamp(0, width) as u32,
                top: region.rect.top.clamp(0, height) as u32,
                front: 0,
                right: region.rect.right.clamp(0, width) as u32,
                bottom: region.rect.bottom.clamp(0, height) as u32,
                back: 1,
            };
            if area.right <= area.left || area.bottom <= area.top {
                continue;
            }
            let refreshed = self.cells.get(&region.get_key());
            let window = windows.entry(region.window).or_default();
            window.cells.push((region, area));
            window.missing |= refreshed.is_none();
            window.due |=
                region.divisor <= 1 || refreshed.is_none_or(|at| now - *at >= get_interval(region));
        }

        let copy = |to: &ID3D11Texture2D, from: &ID3D11Texture2D, area: &D3D11_BOX| unsafe {
            context.CopySubresourceRegion(to, 0, area.left, area.top, 0, from, 0, Some(area));
        };
        let mut next_due = None::<Instant>;
        let mut wait_until = |at: Instant| {
            next_due = Some(next_due.map_or(at, |due| due.min(at)));
        };
        let (mut held, mut refreshed, mut unlike, mut unnumbered) = (0, 0, 0, 0);
        for WindowCells {
            cells,
            missing,
            due,
        } in windows.values()
        {
            let like = is_as_laid_out(cells[0].0);
            if like && *due {
                for (region, area) in cells {
                    copy(&self.texture, frame, area);
                    self.cells.insert(region.get_key(), now);
                    refreshed += u64::from(region.divisor > 1);
                }
                continue;
            }
            if !like {
                unlike += 1;
                // The layout follows within a few ms; a frame then, in case nothing
                // else changes
                wait_until(now + Duration::from_millis(8));
            }
            // Its last pixels; without them for every cell, the frame is not
            // drawn at all (it carries no layout number)
            if *missing {
                if let Some(black) = &self.black {
                    let top = self.desc.Height - MARKER_ROWS as u32;
                    unsafe { context.CopySubresourceRegion(frame, 0, 0, top, 0, black, 0, None) };
                    unnumbered += 1;
                }
                continue;
            }
            for (region, area) in cells {
                copy(frame, &self.texture, area);
                held += 1;
                if like {
                    wait_until(self.cells[&region.get_key()] + get_interval(region));
                }
            }
        }
        let stats = &mut STATE.lock().stats;
        stats.held += held;
        stats.refreshed += refreshed;
        stats.unlike += unlike;
        stats.unnumbered += unnumbered;
        next_due.map(|due| due.saturating_duration_since(now))
    }
}
