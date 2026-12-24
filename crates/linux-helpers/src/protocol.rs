//! The messages between the session's client and broker. Local to one machine, so in native byte
//! order.

pub const BROKER_SOCKET: &str = "/run/vibeshine/session-broker.sock";
const MAGIC: u32 = 0x56534252;
const VERSION: u16 = 1;
/// Complete activation and restore transactions need up to seven properties for each output in
/// the bounded 64-output topology
pub const MAX_DISPLAY_PROPERTIES: usize = 64 * 7;
pub const MAX_ARGUMENTS: usize = MAX_DISPLAY_PROPERTIES + 1;
pub const MAX_MESSAGE: usize = 131072;
pub const OUTPUT_CHUNK: usize = 16384;
/// No terminal broker acknowledgement was received; mutation completion is unknown
pub const COMPLETION_UNKNOWN: i32 = 125;

pub const REQUEST: u16 = 1;
pub const STDOUT: u16 = 2;
pub const STDERR: u16 = 3;
pub const EXIT: u16 = 4;
pub const BORROW_ACKNOWLEDGED: u16 = 50;
pub const BORROW_RELEASE: u16 = 51;
pub const BORROW_RELEASED: u16 = 52;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Header {
    pub kind: u16,
    pub payload_length: u32,
    pub argument_count: u32,
    pub generation: u64,
    pub status: i32,
}

impl Header {
    pub const SIZE: usize = 32;

    pub fn encode(&self) -> [u8; Self::SIZE] {
        let mut bytes = [0; Self::SIZE];
        bytes[..4].copy_from_slice(&MAGIC.to_ne_bytes());
        bytes[4..6].copy_from_slice(&VERSION.to_ne_bytes());
        bytes[6..8].copy_from_slice(&self.kind.to_ne_bytes());
        bytes[8..12].copy_from_slice(&self.payload_length.to_ne_bytes());
        bytes[12..16].copy_from_slice(&self.argument_count.to_ne_bytes());
        bytes[16..24].copy_from_slice(&self.generation.to_ne_bytes());
        bytes[24..28].copy_from_slice(&self.status.to_ne_bytes());
        bytes
    }

    /// Splits a packet with a valid header into it and exactly the payload it announces
    pub fn split(packet: &[u8]) -> Option<(Self, &[u8])> {
        let (bytes, payload) = packet.split_first_chunk::<{ Self::SIZE }>()?;
        let read_u16 = |at: usize| u16::from_ne_bytes([bytes[at], bytes[at + 1]]);
        let read_u32 = |at: usize| u32::from_ne_bytes(bytes[at..at + 4].try_into().unwrap());
        let header = Self {
            kind: read_u16(6),
            payload_length: read_u32(8),
            argument_count: read_u32(12),
            generation: u64::from_ne_bytes(bytes[16..24].try_into().unwrap()),
            status: read_u32(24) as i32,
        };
        let reserved = read_u32(28);
        (read_u32(0) == MAGIC
            && read_u16(4) == VERSION
            && reserved == 0
            && header.payload_length as usize == payload.len())
        .then_some((header, payload))
    }
}
