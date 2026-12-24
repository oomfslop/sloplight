//! Black frames at the rate of the client

use std::time::Duration;

use super::{
    Capture, Config, Display, Frames, Geometry, HdrMetadata, Info, Status, get_now_ns, run_at_rate,
};

struct Black {
    /// None if it's only for probing encoders
    interval: Option<Duration>,
    is_hdr: bool,
}

impl Capture for Black {
    fn run(&self, frames: &Frames) -> Status {
        let Some(interval) = self.interval else {
            return Status::Error;
        };
        run_at_rate(interval, frames, || {
            if !frames.pull() {
                return Status::Interrupted;
            }
            let now = get_now_ns();
            // Images are black at first
            frames.fill(now, now, |_| Status::Ok)
        })
    }

    fn is_hdr(&self) -> bool {
        self.is_hdr
    }

    fn get_hdr_metadata(&self) -> Option<HdrMetadata> {
        self.is_hdr.then_some(HdrMetadata {
            primaries: [[35400, 14600], [8500, 39850], [6550, 2300]],
            white: [15635, 16450],
            max_display_luminance: 1000,
            min_display_luminance: 1,
            max_content_light_level: 1000,
            max_frame_average_light_level: 250,
            max_full_frame_luminance: 400,
        })
    }
}

pub(super) fn open(config: &Config, has_frames: bool) -> Display {
    let (width, height) = (config.width.max(1), config.height.max(1));
    Display {
        info: Info {
            geometry: Geometry {
                env_width: width,
                env_height: height,
                env_logical_width: width,
                env_logical_height: height,
                width,
                height,
                logical_width: width,
                logical_height: height,
                ..Geometry::default()
            },
            ..Info::default()
        },
        source: Box::new(Black {
            interval: has_frames.then(|| {
                let interval = config.get_interval().unwrap_or(Duration::from_secs(1));
                interval.max(Duration::from_millis(1))
            }),
            is_hdr: config.wants_hdr,
        }),
    }
}
