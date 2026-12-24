//! The picture side of the desk: a window of our own covering a second private display (the
//! "atlas"), on which DWM draws a live thumbnail of every window on the desk, each in a slot of
//! its own, 1:1. The atlas display is what a desk session captures.
//!
//! DWM thumbnails are the compositor's own copy of a window (taskbar previews use them): every
//! kind of window renders, layered skins and XAML menus included, whole even where it hangs off a
//! display, and untouched by whatever overlaps it. Windows that need transparency (menus with
//! their shadow, tooltips) get a second copy on a white backing: with the copy on black, the
//! client recovers exact alpha (a = 1 - (white - black)).
//!
//! The source rectangle of each thumbnail is the slot's capacity, larger than the window: DWM
//! then draws the window 1:1 from its top-left and leaves the rest empty, so a window growing
//! within its slot never shows scaled.
//!
//! When everything does not fit, the windows showing least go in smaller, and the parts of them
//! the user sees go in 1:1 as well ("pieces", thumbnails of just that part): what is on the
//! client's screen never fills more than the screen, which the atlas is larger than, so it stays
//! sharp.
//!
//! A thumbnail is never moved: when a picture goes elsewhere in the atlas, a new thumbnail draws
//! it there and the old one goes. Every frame carries the number of its layout, and frames
//! composed while thumbnails change carry none, so no frame is ever drawn with cells it does not
//! have.

use std::cell::{Cell as StdCell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::mem;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use log::{error, info};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWM_THUMBNAIL_PROPERTIES, DWM_TNP_OPACITY, DWM_TNP_RECTDESTINATION, DWM_TNP_RECTSOURCE,
    DWM_TNP_SOURCECLIENTAREAONLY, DWM_TNP_VISIBLE, DwmFlush, DwmRegisterThumbnail,
    DwmUnregisterThumbnail, DwmUpdateThumbnailProperties,
};
use windows::Win32::Graphics::Gdi::{
    BLACK_BRUSH, BeginPaint, DKGRAY_BRUSH, EndPaint, FillRect, GetStockObject, HBRUSH,
    InvalidateRect, PAINTSTRUCT, UpdateWindow, WHITE_BRUSH,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA,
    GetClientRect, GetMessageW, GetWindowLongPtrW, HWND_TOPMOST, KillTimer, MA_NOACTIVATE, MSG,
    PostQuitMessage, RegisterClassW, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOOWNERZORDER, SWP_NOSIZE, SendMessageW, SetTimer, SetWindowLongPtrW, TranslateMessage,
    WINDOW_EX_STYLE, WM_APP, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND, WM_MOUSEACTIVATE, WM_NCCREATE,
    WM_PAINT, WM_TIMER, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use super::display::default_window_proc;
use super::hold::{self, MARKER_BLOCK, MARKER_ROWS, Region, encode_marker};
use super::window::{Window, get_height, get_width, is_empty, to_bounds};

const SYNC_MESSAGE: u32 = WM_APP + 7;
/// A frame for regions held back, due in as many ms as its wParam says
const HOLD_MESSAGE: u32 = WM_APP + 8;
const TOPMOST_TIMER: usize = 1;
const REFRESH_TIMER: usize = 2;
const HOLD_TIMER: usize = 3;

/// Real pixels around each part's cell, so filtering and chroma at its edges never take in a
/// neighbour's
const PIECE_MARGIN: i32 = 8;
/// The copy on white is at the picture's size (alpha comes from the two copies pixel by pixel). A
/// popup's inside is opaque: only its edges (shadow, rounded corners) need it, strips this wide,
/// each with a margin of real pixels.
const STRIP_WIDTH: i32 = 64;
const STRIP_MARGIN: i32 = 4;
const WHITE_SIZE: i32 = 64;

/// The scales a window goes through as it gives way
const SCALES: [f64; 10] = [1.0, 0.9, 0.8, 0.7, 0.6, 0.5, 0.4, 0.3, 0.2, 0.12];

pub struct Source {
    pub window: Window,
    /// The window's frame size
    pub size: (i32, i32),
    /// Also draw it on white, for exact transparency
    pub alpha: bool,
    /// Higher keeps full size first when the atlas is full
    pub priority: i32,
    /// The parts the user sees (frame coordinates), sharp even when the rest goes smaller
    pub visible: Vec<RECT>,
    /// A popup done with its opening animation (its inside is opaque by now)
    pub settled: bool,
    /// Drawn at 1/n of the frame rate (windows in the background)
    pub divisor: i32,
    /// Not the window the user works in (nor its dialogs, menus)
    pub background: bool,
}

#[derive(Hash)]
pub struct Slot {
    pub window: Window,
    /// Where the window's frame is in the atlas: x, y, w, h
    pub rect: [i32; 4],
    /// The copy on white, -1 without one
    pub alpha: [i32; 2],
    /// The copy on white as edges only (the inside of a popup is opaque): their width, then
    /// where the top, bottom, left and right edge start in the atlas; empty: a whole copy
    pub strips: Vec<i32>,
    /// With a scale below 1, the visible parts 1:1: x, y, w, h in the frame, x, y in the atlas
    pub pieces: Vec<[i32; 6]>,
}

/// Where the windows are drawn
#[derive(Default)]
pub struct Drawn {
    /// With the scale, below 1 only when the atlas is too small for everything
    pub slots: Vec<(Slot, f64)>,
    /// A picture changed place
    pub moved: bool,
    /// The layout number of these slots, in the atlas's pixels
    pub seq: u16,
    /// Diagnostics: repacks that could not leave pictures where they were
    pub hard_repacks: u32,
}

/// Capacity for a window: a little room to grow in a live resize before it needs another slot (a
/// step that outgrows its slot moves it)
fn get_capacity(size: i32, limit: i32, room: Option<i32>) -> i32 {
    match room {
        Some(room) => (size + room + 15) / 16 * 16,
        None => (size + 7) / 8 * 8,
    }
    .min(limit)
}

fn scale_up(size: i32, scale: f64) -> i32 {
    (f64::from(size) * scale).ceil() as i32
}

/// A capacity rect in the atlas; empty: nowhere
#[derive(Clone, Copy, Default, PartialEq)]
struct Cell {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Cell {
    fn overlaps(&self, other: &Self) -> bool {
        self.x < other.x + other.w
            && other.x < self.x + self.w
            && self.y < other.y + other.h
            && other.y < self.y + self.h
    }

    fn is_inside(&self, other: &Self) -> bool {
        self.x >= other.x
            && self.y >= other.y
            && self.x + self.w <= other.x + other.w
            && self.y + self.h <= other.y + other.h
    }

    /// A rect at its top-left
    fn to_rect(self, w: i32, h: i32) -> RECT {
        RECT {
            left: self.x,
            top: self.y,
            right: self.x + w,
            bottom: self.y + h,
        }
    }
}

struct Thumbnail(isize);

impl Drop for Thumbnail {
    fn drop(&mut self) {
        let _ = unsafe { DwmUnregisterThumbnail(self.0) };
    }
}

impl Thumbnail {
    fn register(atlas: Window, source: Window) -> Option<Self> {
        unsafe { DwmRegisterThumbnail(atlas.into(), source.into()) }
            .ok()
            .map(Self)
    }

    fn draw(&self, destination: RECT, source: RECT, visible: bool) -> bool {
        let properties = DWM_THUMBNAIL_PROPERTIES {
            dwFlags: DWM_TNP_RECTDESTINATION
                | DWM_TNP_RECTSOURCE
                | DWM_TNP_VISIBLE
                | DWM_TNP_OPACITY
                | DWM_TNP_SOURCECLIENTAREAONLY,
            rcDestination: destination,
            rcSource: source,
            opacity: 255,
            fVisible: visible.into(),
            fSourceClientAreaOnly: false.into(),
        };
        unsafe { DwmUpdateThumbnailProperties(self.0, &properties) }.is_ok()
    }
}

const WHITE_SOURCE: RECT = RECT {
    left: 0,
    top: 0,
    right: WHITE_SIZE,
    bottom: WHITE_SIZE,
};

struct Piece {
    /// In the frame
    part: RECT,
    cell: Cell,
    thumbnail: Thumbnail,
    /// What the thumbnail was set to draw
    source: Option<RECT>,
}

/// A part of the copy on white
struct WhitePart {
    /// In the picture (host px); the whole copy: the picture
    part: RECT,
    cell: Cell,
    copy: Option<Thumbnail>,
    /// White under it
    _backing: Option<Thumbnail>,
}

/// A thumbnail, where it draws the window and at which scale
struct Picture {
    thumbnail: Thumbnail,
    cell: Cell,
    scale: f64,
}

struct Item {
    /// The copy on black
    picture: Option<Picture>,
    /// Where it is to go
    cell: Cell,
    alpha: bool,
    settled: bool,
    divisor: i32,
    background: bool,
    /// Where the parts of its copy on white are to go
    white_plan: Vec<(RECT, Cell)>,
    white: Vec<WhitePart>,
    size: (i32, i32),
    scale: f64,
    /// The frame's origin inside the window rect
    offset: (i32, i32),
    used: bool,
    /// The visible parts, for pieces when drawn smaller
    want: Vec<RECT>,
    /// Where its pieces are to go
    plan: Vec<(RECT, Cell)>,
    pieces: Vec<Piece>,
    /// Where it was last drawn whole at 1:1 (its parts can go back there, pixel for pixel)
    full_at: Option<Cell>,
    /// Being resized until then (more room)
    resizing_until: Option<Instant>,
    /// Its pieces only where room is left
    loose: bool,
}

impl Default for Item {
    fn default() -> Self {
        Self {
            picture: None,
            cell: Cell::default(),
            alpha: false,
            settled: true,
            divisor: 1,
            background: false,
            white_plan: Vec::new(),
            white: Vec::new(),
            size: (0, 0),
            scale: 1.0,
            offset: (0, 0),
            used: false,
            want: Vec::new(),
            plan: Vec::new(),
            pieces: Vec::new(),
            full_at: None,
            resizing_until: None,
            loose: false,
        }
    }
}

impl Item {
    /// A part grown by a margin, inside the frame
    fn grow(&self, part: &RECT, margin: i32) -> RECT {
        RECT {
            left: (part.left - margin).max(0),
            top: (part.top - margin).max(0),
            right: (part.right + margin).min(self.size.0),
            bottom: (part.bottom + margin).min(self.size.1),
        }
    }

    /// A part of the frame as a rect of the window
    fn to_source(&self, part: &RECT) -> RECT {
        let (x, y) = self.offset;
        RECT {
            left: part.left + x,
            top: part.top + y,
            right: part.right + x,
            bottom: part.bottom + y,
        }
    }

    /// Draws the window from the frame's origin with the capacity as source: 1:1 (or the slot's
    /// scale), the window anchored top-left, its growth room left empty
    fn draw_whole(&self, thumbnail: &Thumbnail, cell: &Cell) -> bool {
        let unscale = |size: i32| (f64::from(size) / self.scale).round() as i32;
        let source = Cell::default().to_rect(unscale(cell.w), unscale(cell.h));
        let source = self.to_source(&source);
        thumbnail.draw(cell.to_rect(cell.w, cell.h), source, true)
    }

    fn draw_white(&self, white: &WhitePart) {
        let Some(copy) = &white.copy else {
            return;
        };
        if to_bounds(&white.part) == [0, 0, self.size.0, self.size.1] {
            self.draw_whole(copy, &white.cell);
            return;
        }
        let edge = self.grow(&white.part, STRIP_MARGIN);
        let destination = white.cell.to_rect(get_width(&edge), get_height(&edge));
        copy.draw(destination, self.to_source(&edge), true);
    }

    /// The parts of the copy on white at this scale, with the cell size each needs: the edges of
    /// a popup at full size, else whole
    fn plan_white(&self, limit: (i32, i32), scale: f64) -> Vec<(RECT, Cell)> {
        let (w, h) = self.size;
        let create_cell = |w, h| Cell {
            w: get_capacity(w, limit.0, None),
            h: get_capacity(h, limit.1, None),
            ..Cell::default()
        };
        let edge = STRIP_WIDTH;
        // Opening, a popup slides in: its inside is not drawn yet, so a whole copy
        if self.settled && scale == 1.0 && w >= 3 * edge && h >= 3 * edge {
            return [
                [0, 0, w, edge],
                [0, h - edge, w, h],
                [0, edge, edge, h - edge],
                [w - edge, edge, w, h - edge],
            ]
            .map(|[left, top, right, bottom]| {
                let part = RECT {
                    left,
                    top,
                    right,
                    bottom,
                };
                let grown = self.grow(&part, STRIP_MARGIN);
                (part, create_cell(get_width(&grown), get_height(&grown)))
            })
            .into();
        }
        vec![(
            Cell::default().to_rect(w, h),
            create_cell(scale_up(w, scale), scale_up(h, scale)),
        )]
    }

    /// The cells drawing this window 1:1 with its frame's origin at (x, y): where they overlap,
    /// they show the very same pixels
    fn get_same_pixels(&self, x: i32, y: i32) -> Vec<Cell> {
        let whole = self
            .picture
            .iter()
            .filter(|picture| picture.scale == 1.0)
            .map(|picture| (picture.cell, 0, 0));
        let pieces = self.pieces.iter().map(|piece| {
            let grown = self.grow(&piece.part, PIECE_MARGIN);
            (piece.cell, grown.left, grown.top)
        });
        whole
            .chain(pieces)
            .filter(|(cell, left, top)| cell.x - left == x && cell.y - top == y)
            .map(|(cell, ..)| cell)
            .collect()
    }

    /// Draws the pieces as planned: parts already drawn in their cell stay, the rest get
    /// thumbnails of their own, ones no longer planned go. Whether a picture changed place.
    fn show_pieces(&mut self, atlas: Window, window: Window) -> bool {
        let shown = self.picture.is_some() && self.cell.w > 0;
        let mut old = mem::take(&mut self.pieces);
        for (part, cell) in if shown { &self.plan[..] } else { &[] } {
            let kept = old
                .iter()
                .position(|piece| piece.part == *part && piece.cell == *cell);
            let mut piece = match kept {
                Some(index) => old.swap_remove(index),
                None => {
                    let Some(thumbnail) = Thumbnail::register(atlas, window) else {
                        continue;
                    };
                    Piece {
                        part: *part,
                        cell: *cell,
                        thumbnail,
                        source: None,
                    }
                }
            };
            let grown = self.grow(part, PIECE_MARGIN);
            let source = self.to_source(&grown);
            let destination = cell.to_rect(get_width(&grown), get_height(&grown));
            if piece.source != Some(source) && piece.thumbnail.draw(destination, source, true) {
                piece.source = Some(source);
            }
            self.pieces.push(piece);
        }
        !old.is_empty()
    }
}

/// The free and taken space of the atlas
#[derive(Clone)]
struct Space {
    /// The atlas without its marker rows
    size: (i32, i32),
    taken: Vec<Cell>,
}

impl Space {
    fn contains(&self, cell: &Cell) -> bool {
        let atlas = Cell {
            w: self.size.0,
            h: self.size.1,
            ..Cell::default()
        };
        cell.w > 0 && cell.is_inside(&atlas)
    }

    /// Takes this very cell if it only overlaps cells in `own`
    fn take_over(&mut self, cell: Cell, own: &[Cell]) -> bool {
        let free = self.contains(&cell)
            && self
                .taken
                .iter()
                .all(|taken| !cell.overlaps(taken) || own.contains(taken));
        if free {
            self.taken.push(cell);
        }
        free
    }

    /// MaxRects, best short side fit: the free space is the atlas minus every taken cell, as
    /// maximal free rectangles; the cell goes where it leaves the least on its shorter side
    fn place(&mut self, w: i32, h: i32) -> Option<Cell> {
        let mut free = vec![Cell {
            w: self.size.0,
            h: self.size.1,
            ..Cell::default()
        }];
        for taken in &self.taken {
            let mut next = Vec::new();
            for rect in free {
                if !rect.overlaps(taken) {
                    next.push(rect);
                    continue;
                }
                let (right, bottom) = (rect.x + rect.w, rect.y + rect.h);
                let (taken_right, taken_bottom) = (taken.x + taken.w, taken.y + taken.h);
                let parts = [
                    Cell {
                        w: taken.x - rect.x,
                        ..rect
                    },
                    Cell {
                        x: taken_right,
                        w: right - taken_right,
                        ..rect
                    },
                    Cell {
                        h: taken.y - rect.y,
                        ..rect
                    },
                    Cell {
                        y: taken_bottom,
                        h: bottom - taken_bottom,
                        ..rect
                    },
                ];
                next.extend(parts.into_iter().filter(|part| part.w > 0 && part.h > 0));
            }
            // Without rectangles inside others, one of equal ones kept
            free = next
                .iter()
                .enumerate()
                .filter(|(i, a)| {
                    !next
                        .iter()
                        .enumerate()
                        .any(|(j, b)| *i != j && a.is_inside(b) && (*i > j || **a != *b))
                })
                .map(|(_, rect)| *rect)
                .collect();
        }
        let best = free
            .iter()
            .filter(|rect| rect.w >= w && rect.h >= h)
            .min_by_key(|rect| {
                let (dx, dy) = (rect.w - w, rect.h - h);
                (dx.min(dy), dx.max(dy))
            })?;
        let cell = Cell {
            x: best.x,
            y: best.y,
            w,
            h,
        };
        self.taken.push(cell);
        Some(cell)
    }
}

/// Which pieces of an item a placement needs
#[derive(Clone, Copy, PartialEq)]
enum Pieces {
    /// All of them or it fails
    Required,
    /// Where they fit
    Loose,
    /// None (placed later)
    Skipped,
}

/// Finds places for windows and their pieces.
///
/// Soft: every picture where it is now stays taken, so new places never overlap old ones; a part
/// or window that keeps its place reuses it. Hard (when soft does not fit): pictures can go
/// anywhere.
struct Packer<'a> {
    items: &'a mut BTreeMap<Window, Item>,
    priorities: BTreeMap<Window, i32>,
    space: Space,
    /// The atlas with its marker rows
    limit: (i32, i32),
    now: Instant,
    soft: bool,
    /// Largest first (packs best)
    order: Vec<Window>,
    /// Back-most first
    by_priority: Vec<Window>,
    scales: BTreeMap<Window, f64>,
    /// Windows whose pieces are taken only where room is left, after everything else (least
    /// visible windows, once nothing else gives)
    loose: BTreeSet<Window>,
    /// Of the loose pieces the last packing placed
    loose_area: i64,
}

impl Packer<'_> {
    fn get_priority(&self, window: Window) -> i32 {
        self.priorities.get(&window).copied().unwrap_or(0)
    }

    fn reset(&mut self, soft: bool) {
        self.soft = soft;
        self.space.taken.clear();
        if soft {
            for item in self.items.values() {
                let taken = &mut self.space.taken;
                taken.extend(item.picture.iter().map(|picture| picture.cell));
                taken.extend(item.white.iter().map(|white| white.cell));
                taken.extend(item.pieces.iter().map(|piece| piece.cell));
            }
        }
    }

    /// The visible parts of a picture drawn smaller, each 1:1 in a cell of its own; a part with
    /// no room as a whole is split along its long side (the free space of a full atlas is in
    /// strips). With `required`, all of them or nothing.
    fn place_pieces(&mut self, window: Window, required: bool) -> bool {
        const MOST: usize = 192;
        const SMALLEST: i32 = 128;
        let Some(item) = self.items.get_mut(&window) else {
            return true;
        };
        item.plan.clear();
        if item.scale >= 1.0 {
            return true;
        }
        // Where the window was drawn whole, its parts go to the very place they
        // had in it: wherever they overlap what is (or was just) drawn there, the
        // pixels are the same, so the switch shows in no frame
        let mut own = item
            .full_at
            .map_or_else(Vec::new, |at| item.get_same_pixels(at.x, at.y));
        let mut space = self.space.clone();
        let mut parts: Vec<RECT> = item.want.iter().rev().copied().collect();
        while let Some(part) = parts.pop() {
            // A part already drawn stays where it is (soft: its cell is taken
            // for it already)
            let same = item.pieces.iter().find(|piece| piece.part == part);
            if let Some(cell) = same.map(|piece| piece.cell)
                && (self.soft || space.take_over(cell, &[]))
            {
                item.plan.push((part, cell));
                continue;
            }
            let (w, h) = (get_width(&part), get_height(&part));
            let capacity = (
                get_capacity(w + 2 * PIECE_MARGIN, self.limit.0, None),
                get_capacity(h + 2 * PIECE_MARGIN, self.limit.1, None),
            );
            if let Some(full) = item.full_at {
                let grown = item.grow(&part, PIECE_MARGIN);
                let at = Cell {
                    x: full.x + grown.left,
                    y: full.y + grown.top,
                    w: capacity.0,
                    h: capacity.1,
                };
                if space.take_over(at, &own) {
                    own.push(at);
                    item.plan.push((part, at));
                    continue;
                }
            }
            if let Some(cell) = space.place(capacity.0, capacity.1) {
                item.plan.push((part, cell));
                continue;
            }
            if w.max(h) >= 2 * SMALLEST && item.plan.len() + parts.len() + 2 <= MOST {
                let (mut first, mut second) = (part, part);
                if w >= h {
                    first.right = part.left + w / 2 / 8 * 8;
                    second.left = first.right;
                } else {
                    first.bottom = part.top + h / 2 / 8 * 8;
                    second.top = first.bottom;
                }
                parts.extend([second, first]);
                continue;
            }
            if required {
                return false;
            }
        }
        self.space = space;
        true
    }

    fn place_item(&mut self, window: Window, scale: f64, pieces: Pieces) -> bool {
        let Some(item) = self.items.get_mut(&window) else {
            return true;
        };
        // Windows get a little room to grow (live resizes); popups never resize. A window whose
        // size changed lately is being resized: it gets a lot of room, so its picture keeps its
        // cell while it grows.
        let resizing = item.resizing_until.is_some_and(|until| self.now < until);
        let room = (!item.alpha).then_some(if resizing { 512 } else { 64 });
        let w = get_capacity(scale_up(item.size.0, scale), self.limit.0, room);
        let h = get_capacity(scale_up(item.size.1, scale), self.limit.1, room);
        let mut white_plan = if item.alpha {
            item.plan_white(self.space.size, scale)
        } else {
            Vec::new()
        };
        let before = self.space.clone();
        let space = &mut self.space;
        // Where it is drawn now, if that is still the size it needs
        let same = item
            .picture
            .as_ref()
            .map(|picture| picture.cell)
            .filter(|cell| {
                (cell.w, cell.h) == (w, h)
                    && item
                        .picture
                        .as_ref()
                        .is_some_and(|picture| picture.scale == scale)
                    && white_plan.len() == item.white.len()
                    && white_plan
                        .iter()
                        .zip(&item.white)
                        .all(|((part, cell), white)| {
                            white.copy.is_some()
                                && white.part == *part
                                && (white.cell.w, white.cell.h) == (cell.w, cell.h)
                        })
            });
        // Whole again where it was whole, over its own parts there
        let back = item
            .full_at
            .filter(|at| same.is_none() && scale == 1.0 && !item.alpha && (at.w, at.h) == (w, h));
        let kept = same.filter(|cell| {
            self.soft
                || (space.take_over(*cell, &[])
                    && item
                        .white
                        .iter()
                        .all(|white| space.take_over(white.cell, &[])))
        });
        let placed = if let Some(cell) = kept {
            for ((_, cell), white) in white_plan.iter_mut().zip(&item.white) {
                *cell = white.cell;
            }
            Some(cell)
        } else if let Some(at) =
            back.filter(|at| space.take_over(*at, &item.get_same_pixels(at.x, at.y)))
        {
            Some(at)
        } else {
            space.place(w, h).filter(|_| {
                white_plan.iter_mut().all(|(_, cell)| {
                    space
                        .place(cell.w, cell.h)
                        .map(|placed| *cell = placed)
                        .is_some()
                })
            })
        };
        let Some(cell) = placed else {
            self.space = before;
            return false;
        };
        item.scale = scale;
        if pieces == Pieces::Skipped {
            item.plan.clear();
        } else if !self.place_pieces(window, pieces == Pieces::Required) {
            self.space = before;
            return false;
        }
        if let Some(item) = self.items.get_mut(&window) {
            item.cell = cell;
            item.white_plan = white_plan;
        }
        true
    }

    fn get_area(&self, window: Window) -> f64 {
        let item = &self.items[&window];
        let scale = self.scales[&window];
        f64::from(item.size.0)
            * f64::from(item.size.1)
            * scale
            * scale
            * if item.alpha { 2.0 } else { 1.0 }
    }

    /// Everything at the scales chosen; false when it does not fit
    fn pack_all(&mut self) -> bool {
        self.reset(self.soft);
        self.loose_area = 0;
        let mut order = mem::take(&mut self.order);
        order.sort_by(|a, b| self.get_area(*b).total_cmp(&self.get_area(*a)));
        self.order = order.clone();
        for window in order {
            let pieces = if self.loose.contains(&window) {
                Pieces::Skipped
            } else {
                Pieces::Required
            };
            if !self.place_item(window, self.scales[&window], pieces) {
                return false;
            }
        }
        for window in self.by_priority.clone().into_iter().rev() {
            if self.loose.contains(&window) {
                self.place_pieces(window, false);
                self.loose_area += self.items[&window]
                    .plan
                    .iter()
                    .map(|(part, _)| i64::from(get_width(part)) * i64::from(get_height(part)))
                    .sum::<i64>();
            }
        }
        true
    }

    /// Who gives way next and whether by its pieces, the window showing the fewest pixels at its
    /// current scale first: the loss spreads over the least visible windows instead of one
    /// window going very blurry
    fn pick_smaller(&self) -> Option<(Window, bool)> {
        // Other windows (smaller stand-ins, then their tiles best effort), the focused window (to
        // stand-in and tiles: as sharp where seen), popups (what the user reads right now), last
        // the focused window's tiles
        let stages = [(0, false), (0, true), (1, false), (2, false), (1, true)];
        // Keeping everything where it is is worth smaller windows behind, not
        // a smaller popup or a blurrier focused window: those first try a
        // repack that moves pictures
        let count = if self.soft { 2 } else { stages.len() };
        let get_tier = |window: Window| {
            if self.items[&window].alpha {
                2
            } else {
                i32::from(self.get_priority(window) >= i32::MAX / 4)
            }
        };
        stages[..count].iter().find_map(|&(tier, loosens)| {
            let mut windows = self
                .by_priority
                .iter()
                .copied()
                .filter(|window| get_tier(*window) == tier);
            if loosens {
                // As small as it goes: its pieces where room is left
                return windows
                    .find(|window| {
                        !self.loose.contains(window)
                            && self.scales[window] < 1.0
                            && !self.items[window].want.is_empty()
                    })
                    .map(|window| (window, true));
            }
            let get_shown =
                |window: &Window| f64::from(self.get_priority(*window)) * self.scales[window];
            windows
                .filter(|window| self.scales[window] > SCALES[SCALES.len() - 1])
                .min_by(|a, b| get_shown(a).total_cmp(&get_shown(b)))
                .map(|window| (window, false))
        })
    }

    /// Everything again, all at full size; if that does not fit, the back-most windows go
    /// smaller, one step at a time (the client scales them back up)
    fn repack(&mut self, soft: bool) -> bool {
        self.soft = soft;
        self.scales = self.order.iter().map(|window| (*window, 1.0)).collect();
        self.loose.clear();
        for _ in 0..64 {
            if self.pack_all() {
                // Then the stand-ins of windows that went smaller as large as
                // still fits (most visible first): what a move uncovers before
                // its pieces come shows nearly sharp
                let sharp = self.loose_area;
                for window in self.by_priority.clone().into_iter().rev() {
                    let was = self.scales[&window];
                    if was >= 1.0 || self.loose.contains(&window) {
                        continue;
                    }
                    for scale in SCALES.into_iter().take_while(|scale| *scale > was + 1e-9) {
                        self.scales.insert(window, scale);
                        if self.pack_all() && self.loose_area >= sharp {
                            break;
                        }
                        self.scales.insert(window, was);
                    }
                }
                // The last trial may have failed: place everything as chosen
                return self.pack_all();
            }
            let Some((window, loosens)) = self.pick_smaller() else {
                break;
            };
            if loosens {
                self.loose.insert(window);
                continue;
            }
            let scale = self.scales[&window];
            // A window's visible parts stay 1:1 (pieces), so the rest of it
            // goes straight to a small stand-in; popups have no pieces
            let smaller = if self.items[&window].alpha {
                SCALES.into_iter().find(|step| *step < scale - 1e-9)
            } else {
                Some(0.25).filter(|step| *step < scale)
            };
            let smaller = smaller.unwrap_or(SCALES[SCALES.len() - 1]);
            self.scales.insert(window, smaller);
        }
        false
    }

    /// What fits at the scales chosen last, pieces where they fit
    fn place_what_fits(&mut self) {
        self.reset(false);
        for window in self.order.clone() {
            if !self.place_item(window, self.scales[&window], Pieces::Loose)
                && let Some(item) = self.items.get_mut(&window)
            {
                item.cell = Cell::default();
                item.white_plan.clear();
                item.plan.clear();
            }
        }
    }
}

/// What the atlas window's thread keeps
struct Painter {
    monitor: RECT,
    window: Window,
    items: BTreeMap<Window, Item>,
    /// A white window: its thumbnails are the backings and the layout number
    white: Option<Window>,
    marker: Vec<Option<Thumbnail>>,
    /// What the windows asked for at the last sync
    last_area: f64,
    /// Refresh frames still to come after a layout change
    refresh_left: u32,
    /// The layout number painted in the atlas
    seq: u16,
    /// The slots at the last sync
    last_slots: u64,
    hard_repacks: u32,
}

impl Painter {
    /// Shows the layout number as white blocks: thumbnails, so it changes in the same
    /// composition as the pictures. In transition, a code that does not check (frames composed
    /// while the pictures change are not drawn).
    fn set_marker(&self, transition: bool) {
        let bottom = get_height(&self.monitor);
        let code = if transition {
            0xffff
        } else {
            encode_marker(self.seq)
        };
        for (bit, thumbnail) in self.marker.iter().enumerate() {
            if let Some(thumbnail) = thumbnail {
                let block = Cell {
                    x: bit as i32 * MARKER_BLOCK,
                    y: bottom - MARKER_ROWS,
                    ..Cell::default()
                };
                let block = block.to_rect(MARKER_BLOCK, MARKER_ROWS);
                thumbnail.draw(block, WHITE_SOURCE, code >> bit & 1 != 0);
            }
        }
    }

    /// Before the first change the pictures see: right after a composition, the layout number
    /// becomes invalid; after the last, the new number. DWM applies changes in order, so a frame
    /// never carries a number with only some of its changes.
    fn begin_change(&self, changing: &mut bool) {
        if !mem::replace(changing, true) {
            let _ = unsafe { DwmFlush() };
            self.set_marker(true);
        }
    }

    fn sync(&mut self, sources: &[Source]) -> Drawn {
        let limit = (get_width(&self.monitor), get_height(&self.monitor));
        let size = (limit.0, limit.1 - MARKER_ROWS);
        let now = Instant::now();
        let mut changing = false;
        for item in self.items.values_mut() {
            item.used = false;
        }
        let (mut to_place, mut to_piece) = (Vec::new(), Vec::new());
        for source in sources {
            let window = source.window;
            let (w, h) = source.size;
            if w <= 0 || h <= 0 || !window.exists() {
                continue;
            }
            let rect = window.get_rect().unwrap_or_default();
            let frame = window.get_dwm_frame().unwrap_or(rect);
            let mut item = self.items.remove(&window).unwrap_or_default();
            item.used = true;
            let offset = (frame.left - rect.left, frame.top - rect.top);
            let moved_origin = mem::replace(&mut item.offset, offset) != offset;
            item.settled = source.settled;
            item.divisor = source.divisor;
            item.background = source.background;
            let drawn = item.picture.is_some();
            let resized = item.size != source.size;
            let fits = drawn
                && item.cell.w > 0
                && item.cell.w >= scale_up(w, item.scale)
                && item.cell.h >= scale_up(h, item.scale)
                && item.alpha == source.alpha
                && (!source.alpha
                    || (!resized && item.white.len() == item.plan_white(size, item.scale).len()));
            if drawn && resized {
                item.resizing_until = Some(now + Duration::from_secs(1));
            }
            let resizing = item.resizing_until.is_some_and(|until| now < until);
            let shrunk_far = !resizing
                && drawn
                && item.scale == 1.0
                && item.cell.w > get_capacity(w, limit.0, Some(64)) * 2
                && item.cell.h > get_capacity(h, limit.1, Some(64)) * 2;
            item.size = source.size;
            if !fits || shrunk_far {
                to_place.push(window);
            } else if moved_origin && let Some(picture) = &item.picture {
                self.begin_change(&mut changing);
                item.draw_whole(&picture.thumbnail, &picture.cell);
                for white in &item.white {
                    item.draw_white(white);
                }
            }
            item.alpha = source.alpha;
            let want: Vec<RECT> = source
                .visible
                .iter()
                .filter(|_| !source.alpha)
                .map(|part| item.grow(part, 0))
                .filter(|part| !is_empty(part))
                .collect();
            if item.scale < 1.0 && drawn && item.cell.w > 0 && want != item.want {
                to_piece.push(window);
            }
            item.want = want;
            self.items.insert(window, item);
        }
        let count = self.items.len();
        self.items.retain(|_, item| item.used);
        let removed = self.items.len() < count;

        // Something drawn smaller gets another try at full size once space frees
        // up (a window went or shrank)
        let area: f64 = self
            .items
            .values()
            .map(|item| {
                let area = f64::from(item.size.0) * f64::from(item.size.1);
                area * if item.alpha { 2.0 } else { 1.0 }
            })
            .sum();
        // ...or when a window drawn smaller now shows clearly more than one at
        // full size (it came to the front)
        let items = &self.items;
        let get_priorities = |scaled: bool| {
            sources
                .iter()
                .filter(move |source| {
                    items
                        .get(&source.window)
                        .is_some_and(|item| (item.scale < 1.0) == scaled)
                })
                .map(|source| i64::from(source.priority))
        };
        if let Some(most) = get_priorities(true).max() {
            let outranked = get_priorities(false).any(|other| most > other + other / 5 + 20000);
            if removed || area < self.last_area * 0.97 || outranked {
                to_place = self.items.keys().copied().collect();
            }
        }
        self.last_area = area;
        to_piece.retain(|window| !to_place.contains(window));

        let (mut moved, mut hard) = (false, false);
        if !to_place.is_empty() || !to_piece.is_empty() {
            hard = self.find_places(sources, &mut to_place, &to_piece, limit, now);
            self.hard_repacks += u32::from(hard);
            self.begin_change(&mut changing);
            for window in to_place {
                moved |= self.show_item(window);
            }
        }
        for (window, item) in &mut self.items {
            moved |= item.show_pieces(self.window, *window);
        }

        let slots: Vec<(Slot, f64)> = self.items.iter().filter_map(create_slot).collect();
        let mut hash = std::hash::DefaultHasher::new();
        for (slot, _) in &slots {
            std::hash::Hash::hash(slot, &mut hash);
        }
        let hash = std::hash::Hasher::finish(&hash);
        let renumbered = mem::replace(&mut self.last_slots, hash) != hash;
        if renumbered {
            self.seq = (self.seq + 1) & 0xfff;
        }
        // Set before any frame can carry its number
        hold::set_layout(self.window, self.monitor, self.seq, self.get_regions());
        if renumbered || changing {
            self.set_marker(false);
        }
        if renumbered {
            // One more frame a little later, even when nothing else moves (the desktop sends
            // frames only on change)
            self.refresh_left = 8;
            unsafe { SetTimer(Some(self.window.into()), REFRESH_TIMER, 40, None) };
        }
        Drawn {
            slots,
            // Dropped at once, nothing is left where pictures were: the new places
            // hold from the next composition on, as precisely as that can be dated
            moved: moved && !hard,
            seq: self.seq,
            hard_repacks: self.hard_repacks,
        }
    }

    /// Plans where the windows and pieces go, all of them when these alone don't fit. Whether
    /// pictures could not be left where they were.
    fn find_places(
        &mut self,
        sources: &[Source],
        to_place: &mut Vec<Window>,
        to_piece: &[Window],
        limit: (i32, i32),
        now: Instant,
    ) -> bool {
        let priorities: BTreeMap<Window, i32> = sources
            .iter()
            .map(|source| (source.window, source.priority))
            .collect();
        let order: Vec<Window> = self.items.keys().copied().collect();
        let get_priority = |window: &Window| priorities.get(window).copied().unwrap_or(0);
        to_place.sort_by_key(|window| std::cmp::Reverse(get_priority(window)));
        let mut by_priority = order.clone();
        by_priority.sort_by_key(get_priority);
        let mut packer = Packer {
            items: &mut self.items,
            priorities,
            space: Space {
                size: (limit.0, limit.1 - MARKER_ROWS),
                taken: Vec::new(),
            },
            limit,
            now,
            soft: true,
            order,
            by_priority,
            scales: BTreeMap::new(),
            loose: BTreeSet::new(),
            loose_area: 0,
        };
        packer.reset(true);
        let placed = to_piece.iter().all(|window| {
            let required = !packer.items[window].loose;
            packer.place_pieces(*window, required)
        }) && to_place
            .iter()
            .all(|window| packer.place_item(*window, 1.0, Pieces::Required));
        if placed {
            return false;
        }
        let packed = packer.repack(true) || packer.repack(false);
        if !packed {
            packer.place_what_fits();
        }
        to_place.clone_from(&packer.order);
        let hard = !packer.soft;
        let loose = mem::take(&mut packer.loose);
        for (window, item) in &mut self.items {
            item.loose = loose.contains(window);
        }
        info!("Desk atlas: repacked {} windows", to_place.len());
        hard
    }

    /// Draws the window as planned: a picture that changed place gets a new thumbnail there.
    /// Whether one did.
    fn show_item(&mut self, window: Window) -> bool {
        let Some(item) = self.items.get_mut(&window) else {
            return false;
        };
        let mut moved = false;
        let shown = item.cell.w > 0;
        if item.picture.as_ref().is_some_and(|picture| {
            !shown || picture.cell != item.cell || picture.scale != item.scale
        }) {
            item.picture = None;
            moved = true;
        }
        // The copy on white: parts kept where they are, the rest anew
        let mut old = mem::take(&mut item.white);
        for (part, cell) in if shown { &item.white_plan[..] } else { &[] } {
            let kept = old.iter().position(|white| {
                white.copy.is_some() && white.part == *part && white.cell == *cell
            });
            if let Some(index) = kept {
                item.white.push(old.swap_remove(index));
                continue;
            }
            // The backing is registered first, so drawn first
            let backing = self
                .white
                .and_then(|white| Thumbnail::register(self.window, white));
            if let Some(backing) = &backing {
                backing.draw(cell.to_rect(cell.w, cell.h), WHITE_SOURCE, true);
            }
            let white = WhitePart {
                part: *part,
                cell: *cell,
                copy: Thumbnail::register(self.window, window),
                _backing: backing,
            };
            item.draw_white(&white);
            item.white.push(white);
        }
        moved |= !old.is_empty();
        if shown
            && item.picture.is_none()
            && let Some(thumbnail) = Thumbnail::register(self.window, window)
        {
            item.draw_whole(&thumbnail, &item.cell);
            if item.scale == 1.0 && !item.alpha {
                item.full_at = Some(item.cell);
            }
            item.picture = Some(Picture {
                thumbnail,
                cell: item.cell,
                scale: item.scale,
            });
        }
        moved
    }

    /// Every cell, whose picture at which size, for the frames of this layout; windows in the
    /// background at a lower frame rate
    fn get_regions(&self) -> Vec<Region> {
        self.items
            .iter()
            .filter(|(_, item)| item.cell.w > 0)
            .filter_map(|(window, item)| Some((*window, item, item.picture.as_ref()?)))
            .flat_map(|(window, item, picture)| {
                let white = item.white.iter().filter(|white| white.copy.is_some());
                std::iter::once(picture.cell)
                    .chain(white.map(|white| white.cell))
                    .chain(item.pieces.iter().map(|piece| piece.cell))
                    .filter(|cell| cell.w > 0 && cell.h > 0)
                    .map(move |cell| Region {
                        rect: cell.to_rect(cell.w, cell.h),
                        divisor: item.divisor,
                        window,
                        size: item.size,
                        background: item.background,
                    })
            })
            .collect()
    }
}

fn create_slot((window, item): (&Window, &Item)) -> Option<(Slot, f64)> {
    let cell = item.cell;
    if item.picture.is_none() || cell.w <= 0 {
        return None;
    }
    let scale_size = |size: i32| (f64::from(size) * item.scale).round() as i32;
    let mut slot = Slot {
        window: *window,
        rect: [
            cell.x,
            cell.y,
            scale_size(item.size.0),
            scale_size(item.size.1),
        ],
        alpha: [-1, -1],
        strips: Vec::new(),
        pieces: Vec::new(),
    };
    // Where a part's own top-left is in its cell (inside its margin)
    let locate = |part: &RECT, cell: &Cell, margin: i32| {
        let grown = item.grow(part, margin);
        [
            cell.x + part.left - grown.left,
            cell.y + part.top - grown.top,
        ]
    };
    match &item.white[..] {
        [whole] => slot.alpha = [whole.cell.x, whole.cell.y],
        [first, ..] if item.white.len() == 4 => {
            slot.alpha = locate(&first.part, &first.cell, STRIP_MARGIN);
            slot.strips.push(STRIP_WIDTH);
            for white in &item.white {
                slot.strips
                    .extend(locate(&white.part, &white.cell, STRIP_MARGIN));
            }
        }
        _ => {}
    }
    slot.pieces = item
        .pieces
        .iter()
        .map(|piece| {
            let [x, y, w, h] = to_bounds(&piece.part);
            let [ax, ay] = locate(&piece.part, &piece.cell, PIECE_MARGIN);
            [x, y, w, h, ax, ay]
        })
        .collect();
    Some((slot, item.scale))
}

/// What the window procedure works on, on the window's thread
struct Shared {
    painter: RefCell<Painter>,
    /// The refresh pixel's state
    tick: StdCell<bool>,
}

struct SyncRequest<'a> {
    sources: &'a [Source],
    drawn: Drawn,
}

/// Has the atlas change a pixel in this long, for a frame
pub fn request_frame(atlas: Window, ms: u32) {
    atlas.post(HOLD_MESSAGE, ms as usize);
}

fn get_client_rect(window: HWND) -> RECT {
    let mut rect = RECT::default();
    let _ = unsafe { GetClientRect(window, &mut rect) };
    rect
}

fn get_tick_pixel(client: &RECT) -> RECT {
    RECT {
        left: client.right - 1,
        top: client.bottom - 1,
        ..*client
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_NCCREATE {
        let create = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize) };
    }
    // Lives as long as the window's message loop
    let shared = unsafe { (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Shared).as_ref() };
    match (message, shared) {
        (SYNC_MESSAGE, Some(shared)) => {
            // The sender waits for the answer
            let request = unsafe { &mut *(lparam.0 as *mut SyncRequest) };
            request.drawn = shared.painter.borrow_mut().sync(request.sources);
        }
        (WM_PAINT, _) => {
            let mut paint = PAINTSTRUCT::default();
            unsafe {
                let dc = BeginPaint(hwnd, &mut paint);
                let client = get_client_rect(hwnd);
                FillRect(dc, &client, HBRUSH(GetStockObject(BLACK_BRUSH).0));
                if shared.is_some_and(|shared| shared.tick.get()) {
                    let pixel = get_tick_pixel(&client);
                    FillRect(dc, &pixel, HBRUSH(GetStockObject(DKGRAY_BRUSH).0));
                }
                let _ = EndPaint(hwnd, &paint);
            }
        }
        (WM_ERASEBKGND, _) => return LRESULT(1),
        (WM_TIMER, Some(shared)) if wparam.0 != TOPMOST_TIMER => {
            shared.tick.set(!shared.tick.get());
            unsafe {
                let _ = KillTimer(Some(hwnd), wparam.0);
                let pixel = get_tick_pixel(&get_client_rect(hwnd));
                let _ = InvalidateRect(Some(hwnd), Some(&pixel), false);
                let _ = UpdateWindow(hwnd);
            }
            // After a layout change, a few frames more: what was just placed
            // is refined in them (the encoder sharpens still pictures frame
            // by frame), even when nothing else changes
            let mut painter = shared.painter.borrow_mut();
            if wparam.0 == REFRESH_TIMER && painter.refresh_left > 0 {
                painter.refresh_left -= 1;
                unsafe { SetTimer(Some(hwnd), REFRESH_TIMER, 40, None) };
            }
        }
        (WM_TIMER, _) => {
            // Nothing may cover the atlas: its display is the picture
            let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER;
            Window::from(hwnd).set_position(Some(HWND_TOPMOST), [0; 4], flags);
        }
        (HOLD_MESSAGE, _) => {
            unsafe { SetTimer(Some(hwnd), HOLD_TIMER, wparam.0 as u32, None) };
        }
        (WM_MOUSEACTIVATE, _) => return LRESULT(MA_NOACTIVATE as isize),
        (WM_CLOSE, _) => {
            if let Some(shared) = shared {
                let white = {
                    let mut painter = shared.painter.borrow_mut();
                    painter.items.clear();
                    painter.marker.clear();
                    painter.white.take()
                };
                if let Some(white) = white {
                    let _ = unsafe { DestroyWindow(white.into()) };
                }
            }
            let _ = unsafe { DestroyWindow(hwnd) };
        }
        (WM_DESTROY, _) => unsafe { PostQuitMessage(0) },
        _ => return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
    LRESULT(0)
}

/// Creates the windows and shows them until the atlas closes; sends the atlas window once it is
/// up, nothing when it can't be created
fn run(monitor: RECT, started: mpsc::Sender<Window>) {
    // Thumbnails are sized in physical pixels only for a per-monitor aware window
    unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let shared = Shared {
        painter: RefCell::new(Painter {
            monitor,
            window: Window::NONE,
            items: BTreeMap::new(),
            white: None,
            marker: Vec::new(),
            last_area: 0.0,
            refresh_left: 0,
            seq: 0,
            last_slots: 0,
            hard_repacks: 0,
        }),
        tick: StdCell::new(false),
    };
    let instance = unsafe { GetModuleHandleW(None) }.unwrap_or_default().into();
    let [x, y, w, h] = to_bounds(&monitor);
    let create = |class: PCWSTR, style: WINDOW_EX_STYLE, w: i32, h: i32| {
        let context = Some((&raw const shared).cast());
        unsafe {
            CreateWindowExW(
                style | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class,
                w!(""),
                WS_POPUP,
                x,
                y,
                w,
                h,
                None,
                None,
                Some(instance),
                context,
            )
        }
    };
    let class = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        hInstance: instance,
        lpszClassName: w!("SloplightDeskAtlas"),
        ..Default::default()
    };
    let white_class = WNDCLASSW {
        lpfnWndProc: Some(default_window_proc),
        hInstance: instance,
        lpszClassName: w!("SloplightDeskWhite"),
        hbrBackground: HBRUSH(unsafe { GetStockObject(WHITE_BRUSH) }.0),
        ..Default::default()
    };
    // Fails harmlessly when already registered
    unsafe {
        RegisterClassW(&class);
        RegisterClassW(&white_class);
    }
    let hwnd = match create(class.lpszClassName, WS_EX_TOPMOST, w, h) {
        Ok(hwnd) => hwnd,
        Err(e) => {
            error!(
                "Desk atlas: could not create its window ({})",
                e.code().0 & 0xffff
            );
            return;
        }
    };
    let window = Window::from(hwnd);
    // The white window, under the atlas (covered, its thumbnails still draw)
    let white = create(
        white_class.lpszClassName,
        WINDOW_EX_STYLE(0),
        WHITE_SIZE,
        WHITE_SIZE,
    )
    .ok()
    .map(Window::from);
    let mut marker = Vec::new();
    if let Some(white) = white {
        white.show(SW_SHOWNOACTIVATE);
        let _ = unsafe { UpdateWindow(white.into()) };
        marker = (0..16)
            .map(|_| Thumbnail::register(window, white))
            .collect();
    }
    window.show(SW_SHOWNOACTIVATE);
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    window.set_position(Some(HWND_TOPMOST), [0; 4], flags);
    {
        let mut painter = shared.painter.borrow_mut();
        painter.window = window;
        painter.white = white;
        painter.marker = marker;
        painter.set_marker(false);
    }
    unsafe { SetTimer(Some(hwnd), TOPMOST_TIMER, 250, None) };
    info!("Desk atlas: window on {x},{y} {w}x{h}");
    let _ = started.send(window);
    let mut message = MSG::default();
    while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

/// A window covering a display nothing else uses, kept on top
pub struct Atlas {
    pub monitor: RECT,
    /// None if it couldn't be created
    window: Option<Window>,
    thread: Option<JoinHandle<()>>,
}

impl Atlas {
    pub fn start(monitor: RECT) -> Self {
        let (started, start) = mpsc::channel();
        let thread = thread::spawn(move || run(monitor, started));
        Self {
            monitor,
            window: start.recv().ok(),
            thread: Some(thread),
        }
    }

    /// Shows exactly these windows. Slots are kept while a window fits its slot. Changes take
    /// effect with the next composition.
    pub fn sync(&self, sources: &[Source]) -> Drawn {
        let mut request = SyncRequest {
            sources,
            drawn: Drawn::default(),
        };
        if let Some(window) = self.window {
            // The window's thread does the work: thumbnails and the backings it
            // paints change together, in the order the next composition shows them
            let lparam = LPARAM((&raw mut request) as isize);
            unsafe { SendMessageW(window.into(), SYNC_MESSAGE, None, Some(lparam)) };
        }
        request.drawn
    }
}

impl Drop for Atlas {
    fn drop(&mut self) {
        if let Some(window) = self.window {
            hold::clear(window);
            window.post(WM_CLOSE, 0);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
