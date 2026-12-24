//! What a client asked to be streamed

use std::cmp::Ordering;

use super::backend::{Rational, StreamConfig, VideoFormat};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// The output of the running app, shared by the sessions
    ActiveOutput,
    /// None if the output isn't known
    ExactOutput(Option<String>),
    /// Black frames for input alone
    Black,
}

#[derive(Clone, Debug)]
pub struct Request {
    pub stream: StreamConfig,
    pub source: Source,
    /// The low bit is the full range, the rest the SDR color space: Rec. 601, 709 or 2020
    pub csc_mode: i32,
    /// In 1/1000 fps, 0 if not told
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub encoding_framerate: i32,
    /// Before what error correction, audio and control take
    pub client_bitrate_kbps: i32,
    pub rtx_hdr_peak_nits: i32,
    /// Leaves the cursor out of the capture
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub hides_cursor: bool,
    /// Repeats a still picture about once a second, not at the minimum frame rate
    pub is_quiet_idle: bool,
    pub packet_size: i32,
    pub is_length_prefixed: bool,
    pub min_parity_shards: usize,
}

/// The exact rate of one in 1/100 fps
pub fn get_exact_framerate(framerate_x100: i32) -> Rational {
    let (numerator, denominator) = match framerate_x100 {
        2397 | 2398 => (24000, 1001),
        rate if rate % 2997 == 0 => (rate / 2997 * 30000, 1001),
        rate => {
            let (mut divisor, mut rest) = (rate, 100);
            while rest != 0 {
                (divisor, rest) = (rest, divisor % rest);
            }
            (rate / divisor, 100 / divisor)
        }
    };
    Rational {
        numerator,
        denominator,
    }
}

/// How often a capture for the stream takes a frame. An integer rate slightly above a fractional
/// one of the display follows the display.
pub fn get_pace(stream: &StreamConfig, display_rate: Option<Rational>) -> Rational {
    if stream.framerate_x100 > 0 {
        return get_exact_framerate(stream.framerate_x100);
    }
    let requested = stream.framerate.max(0);
    if let Some(rate) = display_rate
        && requested > 0
        && rate.numerator > 0
        && rate.denominator > 1
    {
        let rounded = (f64::from(rate.numerator) / f64::from(rate.denominator)).round() as i32;
        let mut candidate = rate;
        if rounded > 0 && requested % rounded == 0 {
            candidate.numerator *= requested / rounded;
        } else if rounded > 0 && rounded % requested == 0 {
            candidate.denominator *= rounded / requested;
        }
        let fps = f64::from(candidate.numerator) / f64::from(candidate.denominator);
        if rounded > 0 && f64::from(requested) > fps && fps / f64::from(requested) > 0.99 {
            return candidate;
        }
    }
    Rational {
        numerator: requested,
        denominator: 1,
    }
}

fn compare_paces(a: &StreamConfig, b: &StreamConfig, display_rate: Option<Rational>) -> Ordering {
    let (a, b) = (get_pace(a, display_rate), get_pace(b, display_rate));
    (i64::from(a.numerator) * i64::from(b.denominator))
        .cmp(&(i64::from(b.numerator) * i64::from(a.denominator)))
}

/// What one capture has to do for all its sessions
pub struct Demand {
    pub stream: StreamConfig,
    pub source: Source,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub hides_cursor: bool,
}

impl Demand {
    /// The first session's, at the rate of the fastest
    pub fn combine<'a>(
        mut requests: impl Iterator<Item = &'a Request>,
        display_rate: Option<Rational>,
    ) -> Option<Self> {
        let first = requests.next()?;
        let mut stream = first.stream.clone();
        stream.needs_stable_images = stream.format == VideoFormat::Pyrowave;
        for request in requests {
            let other = &request.stream;
            stream.needs_stable_images |= other.format == VideoFormat::Pyrowave;
            let is_faster = match compare_paces(other, &stream, display_rate) {
                Ordering::Greater => true,
                Ordering::Equal => other.framerate_x100 > 0 && stream.framerate_x100 <= 0,
                Ordering::Less => false,
            };
            if is_faster {
                stream.framerate = other.framerate;
                stream.framerate_x100 = other.framerate_x100;
            }
        }
        Some(Self {
            stream,
            source: first.source.clone(),
            hides_cursor: first.hides_cursor,
        })
    }

    /// Whether the capture running for this also does for the other
    pub fn covers(&self, other: &Self, display_rate: Option<Rational>) -> bool {
        (self.stream.needs_stable_images || !other.stream.needs_stable_images)
            && compare_paces(&self.stream, &other.stream, display_rate).is_eq()
    }
}
