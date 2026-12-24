/// The packets of length-prefixed frames
pub const PACKET_BOUNDARY: usize = 1024;

/// What the packet header takes of a packet, less the RTP header that isn't in its size
pub const SHARD_OVERHEAD_BYTES: i32 = 16;
/// The short frame header, in the first shard of a frame
pub const FRAME_HEADER_BYTES: usize = 8;

const PADDING_MAGIC: u32 = u32::MAX;
const MIN_PADDING_BYTES: usize = 8;

/// The bytes of a frame in a shard, 0 if records can't be aligned to shards of that size
pub fn get_shard_payload(packet_size: i32) -> usize {
    let payload = (packet_size - SHARD_OVERHEAD_BYTES).max(0) as usize;
    if payload < 24 || !payload.is_multiple_of(4) {
        return 0;
    }
    payload
}

fn read_u32(bytes: &[u8], position: usize) -> Option<u32> {
    let word = bytes.get(position..position + 4)?;
    Some(u32::from_le_bytes(word.try_into().ok()?))
}

/// The blocks of the coarsest wavelet level, which have the lowest indices
fn get_coarse_block_count(width: u32, height: u32) -> u32 {
    // Dimensions are padded to 32 pixels, at least 128, then halved by five levels. The coarsest
    // one has four bands of three components.
    let count = |extent: u32| (extent.next_multiple_of(32).max(128) >> 5).div_ceil(32);
    count(width) * count(height) * 4 * 3
}

/// Finds the earliest record that's left of at most some size.
///
/// Records are in buckets by their size in words, each in frame order. A minimum segment tree
/// over the buckets has the earliest record left in each.
struct FitIndex {
    /// Per bucket, where what's left of it is in `order`
    buckets: Vec<std::ops::Range<usize>>,
    order: Vec<usize>,
    tree: Vec<usize>,
}

impl FitIndex {
    const LEAVES: usize = 4096;
    const NONE: usize = usize::MAX;

    fn new(words: &[usize]) -> Self {
        let mut order: Vec<usize> = (0..words.len()).collect();
        order.sort_by_key(|&record| words[record]);
        let mut buckets = vec![0..0; Self::LEAVES];
        let mut start = 0;
        for bucket in order.chunk_by(|&a, &b| words[a] == words[b]) {
            buckets[words[bucket[0]]] = start..start + bucket.len();
            start += bucket.len();
        }
        let mut tree = vec![Self::NONE; 2 * Self::LEAVES];
        for (leaf, bucket) in tree[Self::LEAVES..].iter_mut().zip(&buckets) {
            *leaf = order[bucket.clone()].first().copied().unwrap_or(Self::NONE);
        }
        for node in (1..Self::LEAVES).rev() {
            tree[node] = tree[2 * node].min(tree[2 * node + 1]);
        }
        Self {
            buckets,
            order,
            tree,
        }
    }

    fn find_fitting(&self, max_words: usize) -> usize {
        let mut best = Self::NONE;
        let mut low = Self::LEAVES;
        let mut high = Self::LEAVES + max_words.min(Self::LEAVES - 1) + 1;
        while low < high {
            if low & 1 != 0 {
                best = best.min(self.tree[low]);
                low += 1;
            }
            if high & 1 != 0 {
                high -= 1;
                best = best.min(self.tree[high]);
            }
            low >>= 1;
            high >>= 1;
        }
        best
    }

    fn find_exact(&self, words: usize) -> usize {
        self.tree
            .get(Self::LEAVES + words)
            .copied()
            .unwrap_or(Self::NONE)
    }

    /// Removes the earliest record of that size
    fn remove(&mut self, words: usize) {
        let bucket = &mut self.buckets[words];
        bucket.start += 1;
        let mut node = Self::LEAVES + words;
        self.tree[node] = self.order[bucket.clone()]
            .first()
            .copied()
            .unwrap_or(Self::NONE);
        while node > 1 {
            node >>= 1;
            self.tree[node] = self.tree[2 * node].min(self.tree[2 * node + 1]);
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RecordFrame {
    /// Through the last record of the coarsest wavelet level, without which a frame can't be
    /// decoded
    pub critical_bytes: usize,
    pub padding_bytes: usize,
}

/// Replaces `output` with a frame of records, from an image encoded as one packet: a sequence
/// header, then block records. None if it isn't valid.
///
/// The coarsest wavelet level goes first, as its shards are the ones worth parity, then
/// everything else. Within both, records too large to share a shard come first, in frame order.
/// The others are packed first-fit without crossing shards, and padding fills what none fits, so
/// that shards after the large records start with a record. Frames over `limit` have no padding.
pub fn write_record_frame(
    bitstream: &[u8],
    shard_payload: usize,
    limit: usize,
    output: &mut Vec<u8>,
) -> Option<RecordFrame> {
    const SEQUENCE_HEADER_BYTES: usize = 8;

    output.clear();
    let sequence = read_u32(bitstream, 0)?;
    if bitstream.len() < SEQUENCE_HEADER_BYTES || sequence >> 31 == 0 || bitstream.len() > limit {
        return None;
    }
    let coarse_blocks =
        get_coarse_block_count((sequence & 0x3fff) + 1, ((sequence >> 14) & 0x3fff) + 1);
    let mut levels: [Vec<&[u8]>; 2] = Default::default();
    let mut position = SEQUENCE_HEADER_BYTES;
    while position < bitstream.len() {
        let header = read_u32(bitstream, position)?;
        let block = read_u32(bitstream, position + 4)? >> 8;
        let bytes = ((header >> 16) & 0xfff) as usize * 4;
        if header >> 31 != 0 || bytes < 8 {
            return None;
        }
        let record = bitstream.get(position..position + bytes)?;
        levels[usize::from(block >= coarse_blocks)].push(record);
        position += bytes;
    }

    let mut frame = RecordFrame::default();
    output.reserve(bitstream.len());
    output.extend_from_slice(&bitstream[..SEQUENCE_HEADER_BYTES]);
    if shard_payload == 0 {
        output.extend_from_slice(&bitstream[SEQUENCE_HEADER_BYTES..]);
        return Some(frame);
    }

    for (level, records) in levels.iter().enumerate() {
        pack_records(records, shard_payload, output, &mut frame.padding_bytes);
        if level == 0 {
            frame.critical_bytes = output.len();
        }
    }
    if output.len() > limit {
        output.truncate(SEQUENCE_HEADER_BYTES);
        frame = RecordFrame::default();
        for (level, records) in levels.iter().enumerate() {
            for record in records {
                output.extend_from_slice(record);
            }
            if level == 0 {
                frame.critical_bytes = output.len();
            }
        }
    }
    Some(frame)
}

fn pack_records(
    records: &[&[u8]],
    shard_payload: usize,
    output: &mut Vec<u8>,
    padding_bytes: &mut usize,
) {
    let get_room =
        |output: &Vec<u8>| shard_payload - (output.len() + FRAME_HEADER_BYTES) % shard_payload;
    let mut pad = |output: &mut Vec<u8>, bytes: usize| {
        output.extend_from_slice(&PADDING_MAGIC.to_le_bytes());
        output.extend_from_slice(&(bytes as u32 / 4 - 2).to_le_bytes());
        output.resize(output.len() + bytes - MIN_PADDING_BYTES, 0);
        *padding_bytes += bytes;
    };

    // A record 4 bytes smaller than a shard always leaves 4, too few for padding
    let (large, small): (Vec<&[u8]>, Vec<&[u8]>) = records
        .iter()
        .copied()
        .partition(|record| record.len() + MIN_PADDING_BYTES > shard_payload);
    for record in large {
        if record.len() % shard_payload == get_room(output) - 4 {
            pad(output, MIN_PADDING_BYTES);
        }
        output.extend_from_slice(record);
    }

    let words: Vec<usize> = small.iter().map(|record| record.len() / 4).collect();
    let mut fit = FitIndex::new(&words);
    let mut left = small.len();
    while left != 0 {
        let room = get_room(output);
        let mut chosen = fit.find_fitting(room / 4);
        if chosen != FitIndex::NONE && room - words[chosen] * 4 == 4 {
            // Take one that fills the shard or leaves enough for padding instead
            let roomy = if room >= 16 {
                fit.find_fitting((room - 8) / 4)
            } else {
                FitIndex::NONE
            };
            chosen = fit.find_exact(room / 4).min(roomy);
        }
        if chosen == FitIndex::NONE {
            // Never 4: shards start with more, and nothing placed leaves that
            pad(output, room);
            continue;
        }
        fit.remove(words[chosen]);
        output.extend_from_slice(small[chosen]);
        left -= 1;
    }
}

/// Replaces `output` with the packets, each after its length
pub fn write_length_prefixed_frame<'a>(
    packets: impl ExactSizeIterator<Item = &'a [u8]>,
    output: &mut Vec<u8>,
) {
    output.clear();
    output.extend_from_slice(&(packets.len() as u32).to_le_bytes());
    for packet in packets {
        output.extend_from_slice(&(packet.len() as u32).to_le_bytes());
        output.extend_from_slice(packet);
    }
}
