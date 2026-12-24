const TICKS_PER_SECOND: i64 = 10_000_000;

/// Bounded loopback audio on a device-frame timeline with paced silence.
///
/// QPC timestamps pace output, but are not sample-accurate packet positions. Device-frame
/// continuity between clock anchors is used instead, so timestamp jitter cannot punch holes in
/// audio or overwrite the preceding packet's tail.
pub struct Timeline {
    rate: i64,
    channels: usize,
    packet_frames: i64,
    resync_frames: i64,
    margin_frames: i64,
    max_backlog: i64,
    capacity: i64,
    origin: i64,
    cursor: i64,
    next_frame: i64,
    next_device_position: Option<u64>,
    samples: Vec<f32>,
}

impl Timeline {
    pub fn new(
        rate: i64,
        channels: usize,
        packet_frames: i64,
        device_frames: i64,
        origin: i64,
    ) -> Self {
        let capacity = rate.max(4 * (device_frames + packet_frames));
        Timeline {
            rate,
            channels,
            packet_frames,
            resync_frames: device_frames.max(packet_frames),
            margin_frames: 2 * device_frames + packet_frames,
            max_backlog: (2 * device_frames).max(4 * packet_frames),
            capacity,
            origin,
            cursor: 0,
            next_frame: 0,
            next_device_position: None,
            samples: vec![0.0; capacity as usize * channels],
        }
    }

    /// Drops old time after a scheduler stall rather than emit seconds of stale packets in a burst
    pub fn advance(&mut self, now: i64) {
        let frontier = self.get_frame(now.max(self.origin)) - self.margin_frames;
        if frontier - self.cursor > self.max_backlog {
            self.retire(self.cursor.max(frontier - self.packet_frames));
        }
    }

    /// Stores a packet, silent without samples. False if its timestamp can't be trusted.
    pub fn put(
        &mut self,
        timestamp: u64,
        device_position: u64,
        frames: u32,
        samples: Option<&[f32]>,
        discontinuity: bool,
    ) -> bool {
        let (Ok(timestamp), Some(next_device_position)) = (
            i64::try_from(timestamp),
            device_position.checked_add(frames.into()),
        ) else {
            return false;
        };
        if timestamp < self.origin - TICKS_PER_SECOND {
            return false;
        }
        let mut first = self.get_frame(timestamp);
        // A larger offset starts a new segment: loopback can stop producing packets during
        // silence, and the device clock can gradually drift relative to QPC within one session
        if !discontinuity
            && self.next_device_position == Some(device_position)
            && (first - self.next_frame).abs() <= self.resync_frames
        {
            first = self.next_frame;
        }
        let end = first + i64::from(frames);
        if end > self.cursor + self.capacity {
            return false;
        }
        self.next_device_position = Some(next_device_position);
        self.next_frame = end;
        for frame in first.max(self.cursor)..end {
            let source = (frame - first) as usize * self.channels;
            let channels = self.channels;
            let slot = self.get_slot(frame);
            match samples {
                Some(samples) => slot.copy_from_slice(&samples[source..source + channels]),
                None => slot.fill(0.0),
            }
        }
        true
    }

    pub fn get_wait_ms(&self, now: i64) -> u32 {
        let remaining = self.cursor + self.packet_frames + self.margin_frames
            - self.get_frame(now.max(self.origin));
        ((remaining.max(0) * 1000 + self.rate - 1) / self.rate) as u32
    }

    pub fn take(&mut self, now: i64) -> Option<Vec<f32>> {
        if self.get_wait_ms(now) > 0 {
            return None;
        }
        let end = self.cursor + self.packet_frames;
        let mut packet = Vec::with_capacity(self.packet_frames as usize * self.channels);
        for frame in self.cursor..end {
            packet.extend_from_slice(self.get_slot(frame));
        }
        self.retire(end);
        Some(packet)
    }

    fn get_slot(&mut self, frame: i64) -> &mut [f32] {
        let start = (frame % self.capacity) as usize * self.channels;
        &mut self.samples[start..start + self.channels]
    }

    /// The nearest frame to a clock time, negative before the origin. Splits the conversion so
    /// uptime cannot overflow.
    fn get_frame(&self, time: i64) -> i64 {
        let ticks = time - self.origin;
        let scaled = ticks % TICKS_PER_SECOND * self.rate;
        let half = TICKS_PER_SECOND / 2 * if scaled < 0 { -1 } else { 1 };
        ticks / TICKS_PER_SECOND * self.rate + (scaled + half) / TICKS_PER_SECOND
    }

    fn retire(&mut self, next: i64) {
        if next - self.cursor >= self.capacity {
            self.samples.fill(0.0);
        } else {
            for frame in self.cursor..next {
                self.get_slot(frame).fill(0.0);
            }
        }
        self.cursor = next;
    }
}
