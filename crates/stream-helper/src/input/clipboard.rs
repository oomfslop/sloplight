//! Two-way clipboard sync with Apollo and Sloplight hosts. Requests run off
//! the main thread, since a slow or unreachable host must not stall rendering
//! and input processing; the main thread owns the local clipboard.

use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gamestream::http::{HttpError, NvHttp};

use super::{InputEvent, push_input_event};
use crate::config::Host;

#[derive(Clone, Copy, PartialEq)]
pub enum Direction {
    ToHost,
    FromHost,
}

/// What a sync hands back to the main thread
pub struct SyncResult {
    direction: Direction,
    host_sequence: String,
    /// (type, data): "text/plain" (UTF-8), "text/html", "image/png", "text/rtf",
    /// "application/x-chromium-web-custom-data", or a native format name
    formats: Vec<(String, Vec<u8>)>,
    force: bool,
    local_change_count: isize,
    succeeded: bool,
    message: String,
}

pub struct ClipboardSync {
    http: Option<NvHttp>,
    allowed_to_host: bool,
    allowed_from_host: bool,
    in_progress: bool,
    host_sequence: String,
    local_change_count: isize,
    /// Hosts without type=formats (Apollo)
    host_text_only: Arc<AtomicBool>,
}

impl ClipboardSync {
    pub fn new(host: &Host, http: Option<NvHttp>) -> ClipboardSync {
        let allowed = |permission| host.has_apollo_extensions && gamestream::apollo::has(host.apollo_permissions, permission);
        ClipboardSync {
            http,
            allowed_to_host: allowed(gamestream::apollo::CLIPBOARD_SET),
            allowed_from_host: allowed(gamestream::apollo::CLIPBOARD_READ),
            in_progress: false,
            host_sequence: String::new(),
            local_change_count: -1,
            host_text_only: Arc::new(AtomicBool::new(false)),
        }
    }

    /// A forced sync (from the quick menu) returns the toast when it can't start
    pub fn sync(&mut self, direction: Direction, force: bool) -> Option<&'static str> {
        let allowed = if direction == Direction::ToHost { self.allowed_to_host } else { self.allowed_from_host };
        let Some(http) = self.http.clone().filter(|_| allowed) else {
            return force.then_some("Clipboard sync is not permitted for this client");
        };
        if self.in_progress {
            return None;
        }

        let refetch = force && direction == Direction::FromHost;
        let mut request = SyncResult {
            direction,
            host_sequence: if refetch { String::new() } else { self.host_sequence.clone() },
            formats: Vec::new(),
            force,
            local_change_count: pasteboard::get_change_count(),
            succeeded: false,
            message: String::new(),
        };
        if direction == Direction::ToHost {
            if !force && request.local_change_count == self.local_change_count {
                return None;
            }
            // Matches the host's limit
            request.formats = pasteboard::read(32 * 1024 * 1024);
            if request.formats.is_empty() {
                return force.then_some("Clipboard is empty");
            }
        }

        self.in_progress = true;
        let host_text_only = self.host_text_only.clone();
        std::thread::spawn(move || {
            let result = match direction {
                Direction::ToHost => push_to_host(&http, &host_text_only, &mut request).map(|_| "Clipboard sent to host"),
                Direction::FromHost => pull_from_host(&http, &host_text_only, &mut request)
                    .map(|_| if request.formats.is_empty() { "Host clipboard is unchanged" } else { "Clipboard received from host" }),
            };
            request.succeeded = result.is_ok();
            request.message = match result {
                Ok(message) => message.into(),
                Err(e) => format!("Clipboard sync failed: {e}"),
            };
            info!("{}", request.message);
            push_input_event(InputEvent::ClipboardSynced(request));
        });
        None
    }

    /// Returns what to toast for a forced sync
    pub fn on_synced(&mut self, mut result: SyncResult) -> Option<String> {
        self.in_progress = false;
        let toast = result.force.then(|| std::mem::take(&mut result.message));
        if !result.succeeded {
            return toast;
        }
        self.host_sequence = result.host_sequence;
        if result.direction == Direction::ToHost {
            self.local_change_count = result.local_change_count;
            return toast;
        }
        // Something copied here while the host was answering wins
        if !result.formats.is_empty() && (result.force || pasteboard::get_change_count() == result.local_change_count) {
            pasteboard::write(&result.formats);
            self.local_change_count = pasteboard::get_change_count();
        }
        toast
    }
}

fn get_text_sequence(text: &str) -> String {
    let mut hasher = std::hash::DefaultHasher::new();
    text.hash(&mut hasher);
    format!("text:{}", hasher.finish())
}

/// Hosts without type=formats (Apollo) reject it with 400
fn is_formats_unsupported(e: &HttpError, host_text_only: &AtomicBool) -> bool {
    let unsupported = matches!(e, HttpError::Status { code: 400, .. });
    if unsupported {
        host_text_only.store(true, Ordering::Release);
    }
    unsupported
}

fn push_to_host(http: &NvHttp, host_text_only: &AtomicBool, request: &mut SyncResult) -> Result<(), HttpError> {
    if !host_text_only.load(Ordering::Acquire) {
        match http.set_clipboard_formats(&request.formats) {
            Ok(sequence) => {
                request.host_sequence = sequence;
                return Ok(());
            }
            Err(e) if !is_formats_unsupported(&e, host_text_only) => return Err(e),
            Err(_) => {}
        }
    }
    if let Some((_, data)) = request.formats.iter().find(|(kind, _)| kind == "text/plain") {
        let text = String::from_utf8_lossy(data);
        http.set_clipboard_text(&text)?;
        request.host_sequence = get_text_sequence(&text);
    }
    Ok(())
}

fn pull_from_host(http: &NvHttp, host_text_only: &AtomicBool, request: &mut SyncResult) -> Result<(), HttpError> {
    let since = std::mem::take(&mut request.host_sequence);
    if !host_text_only.load(Ordering::Acquire) {
        match http.get_clipboard_formats(&since) {
            Ok(clipboard) => {
                request.host_sequence = clipboard.sequence;
                request.formats = if clipboard.unchanged { Vec::new() } else { clipboard.formats };
                return Ok(());
            }
            Err(e) if !is_formats_unsupported(&e, host_text_only) => return Err(e),
            Err(_) => {}
        }
    }
    let text = http.get_clipboard_text()?;
    request.host_sequence = get_text_sequence(&text);
    if !text.is_empty() && request.host_sequence != since {
        request.formats = vec![("text/plain".into(), text.into_bytes())];
    }
    Ok(())
}

#[cfg(target_os = "macos")]
mod pasteboard {
    use std::ffi::c_void;

    use objc2::rc::Retained;
    use objc2_app_kit::{
        NSBitmapImageFileType, NSBitmapImageRep, NSPasteboard, NSPasteboardType, NSPasteboardTypeHTML, NSPasteboardTypePNG,
        NSPasteboardTypeRTF, NSPasteboardTypeString, NSPasteboardTypeTIFF,
    };
    use objc2_foundation::{NSData, NSDictionary, NSString, ns_string};

    #[link(name = "CoreServices", kind = "framework")]
    unsafe extern "C" {
        static kUTTagClassNSPboardType: *const c_void;
        fn UTTypeCreatePreferredIdentifierForTag(tag_class: *const c_void, tag: *const c_void, conforming_to: *const c_void) -> *mut c_void;
    }

    fn get_translated_types() -> [(&'static str, &'static NSPasteboardType); 5] {
        unsafe {
            [
                ("text/plain", NSPasteboardTypeString),
                ("text/html", NSPasteboardTypeHTML),
                ("image/png", NSPasteboardTypePNG),
                ("text/rtf", NSPasteboardTypeRTF),
                // Chromium/Electron pack DataTransfer custom types into one pickle, named
                // "Chromium Web Custom MIME Data Format" on Windows
                ("application/x-chromium-web-custom-data", ns_string!("org.chromium.web-custom-data")),
            ]
        }
    }

    /// Changes whenever the clipboard does, including through write()
    pub fn get_change_count() -> isize {
        NSPasteboard::generalPasteboard().changeCount()
    }

    /// Translated formats first, at most `max_bytes` of types and data in total
    pub fn read(max_bytes: usize) -> Vec<(String, Vec<u8>)> {
        objc2::rc::autoreleasepool(|_| {
            let pasteboard = NSPasteboard::generalPasteboard();
            let mut formats = Vec::new();
            let mut total = 0;
            let mut add = |kind: String, data: Option<Retained<NSData>>| {
                let Some(data) = data.filter(|d| d.length() != 0) else {
                    return;
                };
                if total + kind.len() + data.length() > max_bytes {
                    return;
                }
                total += kind.len() + data.length();
                formats.push((kind, data.to_vec()));
            };

            let translated = get_translated_types();
            for (kind, native) in translated {
                let mut data = pasteboard.dataForType(native);
                if data.is_none() && native == unsafe { NSPasteboardTypePNG } {
                    data = pasteboard.dataForType(unsafe { NSPasteboardTypeTIFF }).and_then(|tiff| {
                        let image = NSBitmapImageRep::imageRepWithData(&tiff)?;
                        unsafe { image.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new()) }
                    });
                }
                add(kind.into(), data);
            }

            let types = pasteboard.types().map(|t| t.to_vec()).unwrap_or_default();
            for native in &types {
                // AppKit lists each type under its legacy pasteboard name as well
                // (dyn.* or "Apple HTML pasteboard type" next to public.html)
                let uti = unsafe {
                    let tag = Retained::as_ptr(native).cast();
                    let uti = UTTypeCreatePreferredIdentifierForTag(kUTTagClassNSPboardType, tag, std::ptr::null());
                    Retained::from_raw(uti.cast::<NSString>())
                };
                let alias = uti.is_some_and(|uti| **native != *uti && types.iter().any(|t| **t == *uti));
                let skipped = **native == *unsafe { NSPasteboardTypeTIFF } || translated.iter().any(|(_, t)| **native == **t);
                if alias || native.to_string().starts_with("dyn.") || skipped {
                    continue;
                }
                add(native.to_string(), pasteboard.dataForType(native));
            }
            formats
        })
    }

    pub fn write(formats: &[(String, Vec<u8>)]) {
        objc2::rc::autoreleasepool(|_| {
            let pasteboard = NSPasteboard::generalPasteboard();
            pasteboard.clearContents();
            let translated = get_translated_types();
            for (kind, data) in formats {
                let custom;
                let native = match translated.iter().find(|(k, _)| k == kind) {
                    Some((_, native)) => *native,
                    None => {
                        custom = NSString::from_str(kind);
                        &*custom
                    }
                };
                pasteboard.setData_forType(Some(&NSData::with_bytes(data)), native);
            }
        });
    }
}

#[cfg(windows)]
mod pasteboard {
    use std::io::Cursor;

    use clipboard_win::options::NoClear;
    use clipboard_win::{Clipboard, formats, raw};
    use image::codecs::bmp::{BmpDecoder, BmpEncoder};
    use image::{DynamicImage, ImageFormat};

    const BITMAP_FILE_HEADER_SIZE: usize = 14;

    /// Formats whose bytes are the same on both ends
    const RAW_FORMATS: [(&str, &str); 2] =
        [("text/rtf", "Rich Text Format"), ("application/x-chromium-web-custom-data", "Chromium Web Custom MIME Data Format")];

    fn get_format(name: &str) -> Option<u32> {
        raw::register_format(name).map(|f| f.get())
    }

    /// Changes whenever the clipboard does, including through write()
    pub fn get_change_count() -> isize {
        raw::seq_num().map_or(0, |n| n.get() as isize)
    }

    fn open() -> Option<Clipboard> {
        Clipboard::new_attempts(10).inspect_err(|e| warn!("Failed to open the clipboard: {e}")).ok()
    }

    fn read_png() -> Option<Vec<u8>> {
        let mut data = Vec::new();
        if raw::get_vec(get_format("PNG")?, &mut data).is_ok() {
            return Some(data);
        }
        // Windows makes this from any other bitmap format
        raw::get_vec(formats::CF_DIB, &mut data).ok()?;
        let image = DynamicImage::from_decoder(BmpDecoder::new_without_file_header(Cursor::new(data)).ok()?).ok()?;
        let mut png = Vec::new();
        image.write_to(&mut Cursor::new(&mut png), ImageFormat::Png).ok()?;
        Some(png)
    }

    /// At most `max_bytes` of types and data in total
    pub fn read(max_bytes: usize) -> Vec<(String, Vec<u8>)> {
        let Some(_clipboard) = open() else { return Vec::new() };
        let mut formats = Vec::new();
        let mut total = 0;
        let mut add = |kind: &str, data: Vec<u8>| {
            if !data.is_empty() && total + kind.len() + data.len() <= max_bytes {
                total += kind.len() + data.len();
                formats.push((kind.to_string(), data));
            }
        };
        let mut text = Vec::new();
        let _ = raw::get_string(&mut text);
        add("text/plain", text);
        let mut html = Vec::new();
        let _ = get_format("HTML Format").map(|format| raw::get_html(format, &mut html));
        add("text/html", html);
        add("image/png", read_png().unwrap_or_default());
        for (kind, name) in RAW_FORMATS {
            let mut data = Vec::new();
            let _ = get_format(name).map(|format| raw::get_vec(format, &mut data));
            add(kind, data);
        }
        formats
    }

    fn write_png(png: &[u8]) -> Option<()> {
        raw::set_without_clear(get_format("PNG")?, png).ok()?;
        // Most apps only take bitmaps
        let image = image::load_from_memory_with_format(png, ImageFormat::Png).ok()?.into_rgb8();
        let mut bmp = Vec::new();
        BmpEncoder::new(&mut bmp).encode(&image, image.width(), image.height(), image::ExtendedColorType::Rgb8).ok()?;
        raw::set_without_clear(formats::CF_DIB, &bmp[BITMAP_FILE_HEADER_SIZE..]).ok()
    }

    pub fn write(formats: &[(String, Vec<u8>)]) {
        let Some(_clipboard) = open() else { return };
        let _ = raw::empty();
        for (kind, data) in formats {
            let written = match kind.as_str() {
                "text/plain" => raw::set_string_with(&String::from_utf8_lossy(data), NoClear).ok(),
                "text/html" => {
                    get_format("HTML Format").and_then(|format| raw::set_html_with(format, &String::from_utf8_lossy(data), NoClear).ok())
                }
                "image/png" => write_png(data),
                kind => RAW_FORMATS
                    .iter()
                    .find(|(k, _)| *k == kind)
                    .and_then(|(_, name)| raw::set_without_clear(get_format(name)?, data).ok()),
            };
            if written.is_none() {
                info!("{kind} wasn't put on the clipboard");
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod pasteboard {
    use std::ffi::{CStr, CString, c_char, c_void};
    use std::ptr::{null, null_mut};
    use std::sync::Once;
    use std::sync::atomic::{AtomicIsize, Ordering};

    use sdl3_sys::everything::*;

    static CHANGE_COUNT: AtomicIsize = AtomicIsize::new(0);

    /// Our types and what the same is called here
    const TYPES: [(&str, &[&CStr]); 5] = [
        ("text/plain", &[c"text/plain;charset=utf-8", c"text/plain", c"UTF8_STRING", c"TEXT", c"STRING"]),
        ("text/html", &[c"text/html"]),
        ("image/png", &[c"image/png"]),
        ("text/rtf", &[c"text/rtf", c"application/rtf"]),
        ("application/x-chromium-web-custom-data", &[c"chromium/x-web-custom-data"]),
    ];

    unsafe extern "C" fn count_change(_: *mut c_void, event: *mut SDL_Event) -> bool {
        let event = unsafe { &*event };
        if event.event_type() == SDL_EVENT_CLIPBOARD_UPDATE && !unsafe { event.clipboard.owner } {
            CHANGE_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        true
    }

    /// Changes whenever the clipboard does, including through write()
    pub fn get_change_count() -> isize {
        static WATCH: Once = Once::new();
        WATCH.call_once(|| {
            unsafe { SDL_AddEventWatch(Some(count_change), null_mut()) };
        });
        CHANGE_COUNT.load(Ordering::Relaxed)
    }

    /// At most `max_bytes` of types and data in total
    pub fn read(max_bytes: usize) -> Vec<(String, Vec<u8>)> {
        let mut formats = Vec::new();
        let mut total = 0;
        for (kind, names) in TYPES {
            let Some(name) = names.iter().find(|name| unsafe { SDL_HasClipboardData(name.as_ptr()) }) else { continue };
            let mut size = 0;
            let data = unsafe { SDL_GetClipboardData(name.as_ptr(), &mut size) };
            if data.is_null() {
                continue;
            }
            if size != 0 && total + kind.len() + size <= max_bytes {
                total += kind.len() + size;
                formats.push((kind.to_string(), unsafe { std::slice::from_raw_parts(data.cast::<u8>(), size) }.to_vec()));
            }
            unsafe { SDL_free(data) };
        }
        formats
    }

    type Offer = Vec<(CString, Vec<u8>)>;

    unsafe extern "C" fn get_offered(offer: *mut c_void, name: *const c_char, size: *mut usize) -> *const c_void {
        let offer = unsafe { &*offer.cast::<Offer>() };
        let data = if name.is_null() { None } else { offer.iter().find(|(n, _)| &**n == unsafe { CStr::from_ptr(name) }) };
        unsafe { *size = data.map_or(0, |(_, data)| data.len()) };
        data.map_or(null(), |(_, data)| data.as_ptr().cast())
    }

    unsafe extern "C" fn free_offer(offer: *mut c_void) {
        drop(unsafe { Box::from_raw(offer.cast::<Offer>()) });
    }

    pub fn write(formats: &[(String, Vec<u8>)]) {
        let offer: Box<Offer> = Box::new(
            formats
                .iter()
                .filter_map(|(kind, data)| Some((TYPES.iter().find(|(k, _)| k == kind)?.1, data)))
                .flat_map(|(names, data)| names.iter().map(|name| (CString::from(*name), data.clone())))
                .collect(),
        );
        if offer.is_empty() {
            return;
        }
        let mut names: Vec<_> = offer.iter().map(|(name, _)| name.as_ptr()).collect();
        let offer = Box::into_raw(offer).cast();
        if !unsafe { SDL_SetClipboardData(Some(get_offered), Some(free_offer), offer, names.as_mut_ptr(), names.len()) } {
            warn!("SDL_SetClipboardData() failed: {}", crate::session::get_sdl_error());
        }
        CHANGE_COUNT.fetch_add(1, Ordering::Relaxed);
    }
}
