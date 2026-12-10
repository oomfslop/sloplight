struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl BitReader<'_> {
    fn read_bits(&mut self, n: u32) -> Option<u32> {
        let mut value = 0;
        for _ in 0..n {
            let byte = *self.data.get(self.pos / 8)?;
            value = value << 1 | (byte >> (7 - self.pos % 8) & 1) as u32;
            self.pos += 1;
        }
        Some(value)
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.read_bits(1)? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some(((1u64 << zeros) - 1 + self.read_bits(zeros)? as u64) as u32)
    }
}

#[derive(Default)]
struct BitWriter {
    data: Vec<u8>,
    bits: u32,
}

impl BitWriter {
    fn write_bits(&mut self, value: u64, n: u32) {
        for i in (0..n).rev() {
            if self.bits % 8 == 0 {
                self.data.push(0);
            }
            if value >> i & 1 != 0 {
                *self.data.last_mut().unwrap() |= 0x80 >> (self.bits % 8);
            }
            self.bits += 1;
        }
    }

    fn write_ue(&mut self, value: u32) {
        let coded = value as u64 + 1;
        let len = 64 - coded.leading_zeros();
        self.write_bits(0, len - 1);
        self.write_bits(coded, len);
    }
}

struct Copier<'a> {
    r: BitReader<'a>,
    w: BitWriter,
}

impl Copier<'_> {
    fn copy_bits(&mut self, n: u32) -> Option<u32> {
        let value = self.r.read_bits(n)?;
        self.w.write_bits(value as u64, n);
        Some(value)
    }

    fn copy_flag(&mut self) -> Option<bool> {
        Some(self.copy_bits(1)? != 0)
    }

    fn copy_ue(&mut self) -> Option<u32> {
        let value = self.r.read_ue()?;
        self.w.write_ue(value);
        Some(value)
    }

    fn copy_se(&mut self) -> Option<i32> {
        let value = self.copy_ue()?;
        Some(if value & 1 != 0 { value.div_ceil(2) as i32 } else { -((value / 2) as i32) })
    }

    fn copy_scaling_list(&mut self, size: usize) -> Option<()> {
        let (mut last, mut next) = (8, 8);
        for _ in 0..size {
            if next != 0 {
                next = (last + self.copy_se()? + 256) % 256;
            }
            if next != 0 {
                last = next;
            }
        }
        Some(())
    }

    fn copy_hrd_parameters(&mut self) -> Option<()> {
        let cpb_count = self.copy_ue()? + 1;
        self.copy_bits(8)?;
        for _ in 0..cpb_count {
            self.copy_ue()?;
            self.copy_ue()?;
            self.copy_flag()?;
        }
        self.copy_bits(20)?;
        Some(())
    }
}

fn remove_emulation_prevention(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut zeros = 0;
    for &b in data {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

fn add_emulation_prevention(data: &[u8], out: &mut Vec<u8>) {
    let mut zeros = 0;
    for &b in data {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
}

/// An H.264 SPS (with its Annex B start code) rewritten to what VideoToolbox
/// needs for hardware decoding without buffering frames: 1 reference frame and
/// max_dec_frame_buffering 1. None if it already is or can't be parsed.
pub fn fix_sps(data: &[u8]) -> Option<Vec<u8>> {
    let nal_start = data.windows(3).position(|w| w == [0, 0, 1])? + 3;
    data.get(nal_start)?;
    let rbsp = remove_emulation_prevention(&data[nal_start + 1..]);
    let mut c = Copier { r: BitReader { data: &rbsp, pos: 0 }, w: BitWriter::default() };

    let profile_idc = c.copy_bits(8)?;
    c.copy_bits(16)?;
    c.copy_ue()?;
    if [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134].contains(&profile_idc) {
        let chroma_format_idc = c.copy_ue()?;
        if chroma_format_idc == 3 {
            c.copy_flag()?;
        }
        c.copy_ue()?;
        c.copy_ue()?;
        c.copy_flag()?;
        if c.copy_flag()? {
            for i in 0..if chroma_format_idc != 3 { 8 } else { 12 } {
                if c.copy_flag()? {
                    c.copy_scaling_list(if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    c.copy_ue()?;
    match c.copy_ue()? {
        0 => {
            c.copy_ue()?;
        }
        1 => {
            c.copy_flag()?;
            c.copy_se()?;
            c.copy_se()?;
            for _ in 0..c.copy_ue()? {
                c.copy_se()?;
            }
        }
        _ => {}
    }
    let num_ref_frames = c.r.read_ue()?;
    c.w.write_ue(1);
    c.copy_flag()?;
    c.copy_ue()?;
    c.copy_ue()?;
    if !c.copy_flag()? {
        c.copy_flag()?;
    }
    c.copy_flag()?;
    if c.copy_flag()? {
        for _ in 0..4 {
            c.copy_ue()?;
        }
    }

    let mut max_dec_frame_buffering = 0;
    if c.copy_flag()? {
        if c.copy_flag()? && c.copy_bits(8)? == 255 {
            c.copy_bits(32)?;
        }
        if c.copy_flag()? {
            c.copy_flag()?;
        }
        if c.copy_flag()? {
            c.copy_bits(4)?;
            if c.copy_flag()? {
                c.copy_bits(24)?;
            }
        }
        if c.copy_flag()? {
            c.copy_ue()?;
            c.copy_ue()?;
        }
        if c.copy_flag()? {
            c.copy_bits(32)?;
            c.copy_bits(32)?;
            c.copy_flag()?;
        }
        let nal_hrd = c.copy_flag()?;
        if nal_hrd {
            c.copy_hrd_parameters()?;
        }
        let vcl_hrd = c.copy_flag()?;
        if vcl_hrd {
            c.copy_hrd_parameters()?;
        }
        if nal_hrd || vcl_hrd {
            c.copy_flag()?;
        }
        c.copy_flag()?;
        // NVENC doesn't seem to add bitstream restrictions anymore (591.59),
        // so we need to add them ourselves if not present to ensure that
        // the max_dec_frame_buffering option actually takes effect.
        // We use the defaults for everything except max_dec_frame_buffering.
        c.w.write_bits(1, 1);
        if c.r.read_bits(1)? != 0 {
            c.copy_flag()?;
            for _ in 0..5 {
                c.copy_ue()?;
            }
            max_dec_frame_buffering = c.r.read_ue()?;
        } else {
            c.w.write_bits(1, 1);
            for value in [2, 1, 16, 16, 0] {
                c.w.write_ue(value);
            }
        }
        c.w.write_ue(1);
    }
    if num_ref_frames == 1 && max_dec_frame_buffering == 1 {
        return None;
    }
    c.w.write_bits(1, 1);
    let rbsp = c.w.data;

    let mut out = data[..=nal_start].to_vec();
    add_emulation_prevention(&rbsp, &mut out);
    Some(out)
}
