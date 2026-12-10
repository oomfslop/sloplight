//! Two-way clipboard sync with Apollo and Sloplight hosts. Requests run off
//! the main thread, since a slow or unreachable host must not stall rendering
//! and input processing; the main thread owns the local clipboard.

use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gamestream::http::{HttpError, NvHttp};

use super::{InputEvent, push_input_event};
use crate::config::{HelperConfig, Host};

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
}

pub fn create_http(config: &HelperConfig) -> Option<NvHttp> {
    let (identity, host) = (&config.identity, &config.host);
    let identity = gamestream::Identity::from_pem(&identity.unique_id, &identity.certificate_pem, &identity.private_key_pem)
        .inspect_err(|e| warn!("Host requests unavailable: {e}"))
        .ok()?;
    let cert = gamestream::identity::pem_to_der(&host.server_cert_pem);
    let address = gamestream::Address::new(host.address.clone(), host.port);
    Some(NvHttp::new(address, host.https_port, cert, !host.is_nvidia_server_software, Arc::new(identity)))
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

    pub fn sync(&mut self, direction: Direction, force: bool) {
        let allowed = if direction == Direction::ToHost { self.allowed_to_host } else { self.allowed_from_host };
        let Some(http) = self.http.clone().filter(|_| allowed) else {
            if force {
                // ponytail: no quick menu toasts yet
                info!("Clipboard sync is not permitted for this client");
            }
            return;
        };
        if self.in_progress {
            return;
        }

        let refetch = force && direction == Direction::FromHost;
        let mut request = SyncResult {
            direction,
            host_sequence: if refetch { String::new() } else { self.host_sequence.clone() },
            formats: Vec::new(),
            force,
            local_change_count: pasteboard::get_change_count(),
            succeeded: false,
        };
        if direction == Direction::ToHost {
            if !force && request.local_change_count == self.local_change_count {
                return;
            }
            // Matches the host's limit
            request.formats = pasteboard::read(32 * 1024 * 1024);
            if request.formats.is_empty() {
                if force {
                    info!("Clipboard is empty");
                }
                return;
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
            match result {
                Ok(message) => info!("{message}"),
                Err(e) => info!("Clipboard sync failed: {e}"),
            }
            push_input_event(InputEvent::ClipboardSynced(request));
        });
    }

    pub fn on_synced(&mut self, result: SyncResult) {
        self.in_progress = false;
        if !result.succeeded {
            return;
        }
        self.host_sequence = result.host_sequence;
        if result.direction == Direction::ToHost {
            self.local_change_count = result.local_change_count;
            return;
        }
        if result.formats.is_empty() {
            return;
        }
        // Something copied here while the host was answering wins
        if !result.force && pasteboard::get_change_count() != result.local_change_count {
            return;
        }
        pasteboard::write(&result.formats);
        self.local_change_count = pasteboard::get_change_count();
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

// ponytail: no clipboard sync off macOS yet, port it with the Windows build
#[cfg(not(target_os = "macos"))]
mod pasteboard {
    pub fn get_change_count() -> isize {
        0
    }

    pub fn read(_: usize) -> Vec<(String, Vec<u8>)> {
        Vec::new()
    }

    pub fn write(_: &[(String, Vec<u8>)]) {}
}
