//! Diagnostic records of the video timing, in files on a tmpfs

use std::fmt;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::slice;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

const PATH: &str = "/run/vibeshine/host/drm-timing.trace";
const PREVIOUS_PATH: &str = "/run/vibeshine/host/drm-timing.trace.previous";

struct Writer {
    file: BufWriter<File>,
    size: usize,
    unflushed: u32,
    flushed_at: Instant,
}

fn open() -> Option<Writer> {
    Some(Writer {
        file: BufWriter::with_capacity(1 << 20, File::create(PATH).ok()?),
        size: 0,
        unflushed: 0,
        flushed_at: Instant::now(),
    })
}

static WRITER: LazyLock<Mutex<Option<Writer>>> = LazyLock::new(|| Mutex::new(open()));

/// False if they can't be written
pub fn write(record: fmt::Arguments) -> bool {
    write_bytes(record.to_string().as_bytes())
}

fn write_bytes(record: &[u8]) -> bool {
    const MAX_SIZE: usize = 128 << 20;

    let mut guard = WRITER.lock();
    let Some(writer) = &mut *guard else {
        return false;
    };
    if writer.size + record.len() + 1 > MAX_SIZE {
        let _ = writer.file.flush();
        let _ = fs::rename(PATH, PREVIOUS_PATH);
        *guard = open();
    }
    let Some(writer) = &mut *guard else {
        return false;
    };
    let _ = writer.file.write_all(record);
    let _ = writer.file.write_all(b"\n");
    writer.size += record.len() + 1;
    writer.unflushed += 1;
    if writer.unflushed >= 1024 || writer.flushed_at.elapsed() >= Duration::from_secs(1) {
        let _ = writer.file.flush();
        writer.unflushed = 0;
        writer.flushed_at = Instant::now();
    }
    true
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_linux_timing_trace_write(record: *const u8, length: usize) {
    write_bytes(unsafe { slice::from_raw_parts(record, length) });
}
