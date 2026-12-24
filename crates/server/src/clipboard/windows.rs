use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::io::OwnedHandle;
use std::thread::{self, sleep};
use std::time::Duration;

use log::warn;
use windows::Win32::Foundation::{GetLastError, GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::Graphics::Gdi::HBITMAP;
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
    GetClipboardFormatNameW, GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::{CF_BITMAP, CF_DIB, CF_UNICODETEXT};
use windows::core::{HSTRING, PCWSTR, w};

use crate::{bitmap, spawn, win};

/// Fits an HTTP response
const MAX_BYTES: usize = 32 * 1024 * 1024;
const FRAGMENT_START: &[u8] = b"<!--StartFragment-->";
const FRAGMENT_END: &[u8] = b"<!--EndFragment-->";
const HTML: PCWSTR = w!("HTML Format");
const PNG: PCWSTR = w!("PNG");
const RTF: PCWSTR = w!("Rich Text Format");
/// Chromium and Electron pack DataTransfer's custom types into one pickle, named
/// "org.chromium.web-custom-data" on macOS
const CHROMIUM: PCWSTR = w!("Chromium Web Custom MIME Data Format");
const CHROMIUM_TYPE: &str = "application/x-chromium-web-custom-data";

/// Type and data
type Format = (String, Vec<u8>);

struct Clipboard;

impl Clipboard {
    fn open() -> Option<Self> {
        for _ in 0..10 {
            if unsafe { OpenClipboard(None) }.is_ok() {
                return Some(Self);
            }
            // Another process may hold it open
            sleep(Duration::from_millis(10));
        }
        warn!(
            "Clipboard: OpenClipboard failed: {}",
            unsafe { GetLastError() }.0
        );
        None
    }

    fn read(&self, format: u32) -> Option<Vec<u8>> {
        unsafe {
            let global = HGLOBAL(GetClipboardData(format).ok()?.0);
            let bytes = GlobalLock(global).cast::<u8>();
            if bytes.is_null() {
                return None;
            }
            let data = std::slice::from_raw_parts(bytes, GlobalSize(global)).to_vec();
            let _ = GlobalUnlock(global);
            Some(data)
        }
    }

    fn read_text(&self) -> Option<String> {
        let units: Vec<u16> = self
            .read(CF_UNICODETEXT.0.into())?
            .chunks_exact(2)
            .map(|unit| u16::from_ne_bytes([unit[0], unit[1]]))
            .take_while(|&unit| unit != 0)
            .collect();
        Some(String::from_utf16_lossy(&units))
    }

    fn read_all(&self, max_bytes: usize) -> Vec<Format> {
        let mut formats: Vec<Format> = Vec::new();
        let mut total = 0;
        let mut add = |kind: &str, data: Option<Vec<u8>>| {
            if let Some(data) = data.filter(|data| !data.is_empty())
                && total + kind.len() + data.len() <= max_bytes
            {
                total += kind.len() + data.len();
                formats.push((kind.into(), data));
            }
        };
        let [html, png, rtf, chromium] =
            [HTML, PNG, RTF, CHROMIUM].map(|name| unsafe { RegisterClipboardFormatW(name) });
        let is_available = |format: u32| unsafe { IsClipboardFormatAvailable(format) }.is_ok();

        if is_available(CF_UNICODETEXT.0.into()) {
            add("text/plain", self.read_text().map(String::into_bytes));
        }
        if is_available(html) {
            let page = self.read(html);
            add(
                "text/html",
                page.and_then(|data| parse_cf_html(&data).map(<[u8]>::to_vec)),
            );
        }
        if is_available(png) {
            add("image/png", self.read(png));
        } else if is_available(CF_BITMAP.0.into()) {
            let image = unsafe { GetClipboardData(CF_BITMAP.0.into()) }.ok();
            add(
                "image/png",
                image.and_then(|image| bitmap::encode_opaque(HBITMAP(image.0))),
            );
        }
        if is_available(rtf) {
            let mut text = self.read(rtf).unwrap_or_default();
            text.truncate(text.iter().position(|&c| c == 0).unwrap_or(text.len()));
            add("text/rtf", Some(text));
        }
        if is_available(chromium) {
            add(CHROMIUM_TYPE, self.read(chromium));
        }
        // Registered formats hold plain memory. The predefined ones below 0xC000 are handles or
        // made from the above.
        let mut format = 0;
        loop {
            format = unsafe { EnumClipboardFormats(format) };
            if format == 0 {
                break;
            }
            if format < 0xC000 || [html, png, rtf, chromium].contains(&format) {
                continue;
            }
            let mut name = [0; 256];
            let length = unsafe { GetClipboardFormatNameW(format, &mut name) };
            if length > 0 {
                add(
                    &String::from_utf16_lossy(&name[..length as usize]),
                    self.read(format),
                );
            }
        }
        formats
    }

    fn write(&self, format: u32, data: &[u8]) -> bool {
        unsafe {
            let global = match GlobalAlloc(GMEM_MOVEABLE, data.len()) {
                Ok(global) => global,
                Err(e) => {
                    warn!("Clipboard: GlobalAlloc failed: {e}");
                    return false;
                }
            };
            let bytes = GlobalLock(global).cast::<u8>();
            if bytes.is_null() {
                warn!("Clipboard: GlobalLock failed: {}", GetLastError().0);
                let _ = GlobalFree(Some(global));
                return false;
            }
            std::ptr::copy_nonoverlapping(data.as_ptr(), bytes, data.len());
            let _ = GlobalUnlock(global);
            // Windows owns the memory once this succeeds
            if let Err(e) = SetClipboardData(format, Some(HANDLE(global.0))) {
                warn!("Clipboard: SetClipboardData({format}) failed: {e}");
                let _ = GlobalFree(Some(global));
                return false;
            }
        }
        true
    }

    fn write_named(&self, name: PCWSTR, data: &[u8]) -> bool {
        let format = unsafe { RegisterClipboardFormatW(name) };
        format != 0 && self.write(format, data)
    }

    fn write_format(&self, kind: &str, data: &[u8]) -> bool {
        match kind {
            "text/plain" => {
                let text: Vec<u8> = to_crlf(&String::from_utf8_lossy(data))
                    .encode_utf16()
                    .chain([0])
                    .flat_map(u16::to_ne_bytes)
                    .collect();
                self.write(CF_UNICODETEXT.0.into(), &text)
            }
            "text/html" => self.write_named(HTML, &[&make_cf_html(data)[..], b"\0"].concat()),
            "image/png" => {
                let is_png_written = self.write_named(PNG, data);
                bitmap::make_dib(data).is_some_and(|dib| self.write(CF_DIB.0.into(), &dib))
                    || is_png_written
            }
            "text/rtf" => self.write_named(RTF, &[data, b"\0"].concat()),
            CHROMIUM_TYPE => self.write_named(CHROMIUM, data),
            _ => self.write_named(PCWSTR(HSTRING::from(kind).as_ptr()), data),
        }
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

fn find(text: &[u8], part: &[u8]) -> Option<usize> {
    text.windows(part.len()).position(|window| window == part)
}

fn to_crlf(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut last = '\0';
    for c in text.chars() {
        if c == '\n' && last != '\r' {
            result.push('\r');
        }
        result.push(c);
        last = c;
    }
    result
}

/// The page in a CF_HTML: an ASCII header has byte offsets into the UTF-8 data
fn parse_cf_html(data: &[u8]) -> Option<&[u8]> {
    // -1, which doesn't parse, if the header says there's none
    let get_offset = |key: &str| {
        let value = data[find(data, key.as_bytes())? + key.len()..].trim_ascii_start();
        let end = value.iter().position(|c| !c.is_ascii_digit());
        let digits = str::from_utf8(&value[..end.unwrap_or(value.len())]).ok()?;
        digits.parse::<usize>().ok()
    };
    let get_range = |start, end| get_offset(start).zip(get_offset(end));
    let (start, end) = get_range("StartHTML:", "EndHTML:")
        .or_else(|| get_range("StartFragment:", "EndFragment:"))?;
    data.get(start..end)
}

fn make_cf_html(html: &[u8]) -> Vec<u8> {
    let has_fragment = find(html, FRAGMENT_START).is_some() && find(html, FRAGMENT_END).is_some();
    let body = if has_fragment {
        html.to_vec()
    } else {
        [
            b"<html><body>",
            FRAGMENT_START,
            html,
            FRAGMENT_END,
            b"</body></html>",
        ]
        .concat()
    };
    let make_header = |[start, end, fragment_start, fragment_end]: [usize; 4]| {
        format!(
            "Version:0.9\r\nStartHTML:{start:010}\r\nEndHTML:{end:010}\r\nStartFragment:{fragment_start:010}\r\nEndFragment:{fragment_end:010}\r\n"
        )
        .into_bytes()
    };
    let size = make_header([0; 4]).len();
    let mut data = make_header([
        size,
        size + body.len(),
        size + find(&body, FRAGMENT_START).unwrap_or(0) + FRAGMENT_START.len(),
        size + find(&body, FRAGMENT_END).unwrap_or(0),
    ]);
    data.extend(body);
    data
}

/// [u32be type length][type][u32be data length][data] for each format
fn encode(formats: &[Format]) -> Vec<u8> {
    let mut encoded = Vec::new();
    for (kind, data) in formats {
        for part in [kind.as_bytes(), data] {
            encoded.extend((part.len() as u32).to_be_bytes());
            encoded.extend(part);
        }
    }
    encoded
}

fn decode(mut encoded: &[u8]) -> Option<Vec<(String, &[u8])>> {
    let mut formats = Vec::new();
    while !encoded.is_empty() {
        let mut take = || {
            let (size, rest) = encoded.split_first_chunk()?;
            let (part, rest) = rest.split_at_checked(u32::from_be_bytes(*size) as usize)?;
            encoded = rest;
            Some(part)
        };
        let kind = String::from_utf8_lossy(take()?).into_owned();
        formats.push((kind, take()?));
    }
    Some(formats)
}

fn write_all(formats: &[(String, &[u8])]) -> bool {
    let Some(clipboard) = Clipboard::open() else {
        return false;
    };
    if let Err(e) = unsafe { EmptyClipboard() } {
        warn!("Clipboard: EmptyClipboard failed: {e}");
        return false;
    }
    let mut is_any_written = false;
    for (kind, data) in formats {
        is_any_written |= clipboard.write_format(kind, data);
    }
    is_any_written
}

/// Reads in a process of the signed-in user: registered formats that the windows of others put on
/// the clipboard, as Chromium's, are hidden from SYSTEM
fn read_as_user() -> io::Result<Vec<u8>> {
    let command = format!(
        "\"{}\" --clipboard-read {MAX_BYTES}",
        std::env::current_exe()?.display()
    );
    let (mut reader, writer) = io::pipe()?;
    let output = spawn::make_inheritable(File::from(OwnedHandle::from(writer)));
    let child = spawn::spawn_captured(&command, &output)?;
    drop(output);
    let mut encoded = Vec::new();
    let (read, has_exited) = thread::scope(|scope| {
        // A hung owner of the clipboard would keep the pipe open forever
        let watchdog = scope.spawn(|| child.wait_or_terminate(Duration::from_secs(10)));
        (
            reader.read_to_end(&mut encoded),
            watchdog.join().unwrap_or(false),
        )
    });
    read?;
    if !has_exited {
        return Err(io::ErrorKind::TimedOut.into());
    }
    match child.get_exit_code() {
        0 => Ok(encoded),
        code => Err(io::Error::other(format!("exit code {code:?}"))),
    }
}

pub fn read_text() -> String {
    Clipboard::open()
        .and_then(|clipboard| clipboard.read_text())
        .unwrap_or_default()
}

/// Every format, encoded
pub fn read_formats() -> Vec<u8> {
    if win::is_running_as_system() {
        match read_as_user() {
            Ok(encoded) => return encoded,
            Err(e) => warn!("Clipboard: the user clipboard reader failed: {e}"),
        }
    }
    read_own(MAX_BYTES)
}

fn read_own(max_bytes: usize) -> Vec<u8> {
    Clipboard::open().map_or_else(Vec::new, |clipboard| encode(&clipboard.read_all(max_bytes)))
}

/// Changes with the clipboard
pub fn get_sequence() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

pub fn write_text(text: &[u8]) -> bool {
    write_all(&[("text/plain".into(), text)])
}

/// Replaces the clipboard with the encoded formats
pub fn write_formats(encoded: &[u8]) -> bool {
    decode(encoded).is_some_and(|formats| !formats.is_empty() && write_all(&formats))
}

/// The process read_as_user starts: writes the formats to stdout
#[unsafe(no_mangle)]
extern "C" fn rust_clipboard_run_reader(max_bytes: usize) -> i32 {
    let encoded = read_own(max_bytes);
    let mut stdout = io::stdout().lock();
    stdout
        .write_all(&encoded)
        .and_then(|()| stdout.flush())
        .is_err()
        .into()
}
