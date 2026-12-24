// SPDX-License-Identifier: GPL-3.0-or-later

//! The device end of a USB/IP 1.1.1 connection: a DualSense with its audio functions, for one
//! import

use std::collections::VecDeque;
use std::mem;
use std::time::{Duration, Instant};

use super::dualsense::{REPORT_DESCRIPTOR, get_feature};

const VERSION: u16 = 0x0111;
const HEADER_SIZE: usize = 48;
const MAX_BUFFER: usize = 2 * 1024 * 1024;
const NOT_ISOCHRONOUS: u32 = 0xFFFF_FFFF;
const NO_MEMORY: i32 = -12;
const STALL: i32 = -32;
const CANCELED: i32 = -104;

const DEVICE_DESCRIPTOR: [u8; 18] = [
    18, 1, 0x00, 0x02, 0, 0, 0, 64, 0x4c, 0x05, 0xe6, 0x0c, 0x00, 0x01, 1, 2, 3, 1,
];

// The descriptor bytes follow HIDMaestro's MIT dualsense-composite profile.
// Copyright (c) 2026 HIDMaestro Contributors
//
// Permission is hereby granted, free of charge, to any person obtaining
// a copy of this software and associated documentation files (the
// "Software"), to deal in the Software without restriction, including
// without limitation the rights to use, copy, modify, merge, publish,
// distribute, sublicense, and/or sell copies of the Software, and to
// permit persons to whom the Software is furnished to do so, subject to
// the following conditions:
// The above copyright notice and this permission notice shall be
// included in all copies or substantial portions of the Software.
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
// EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
// MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.
// IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
// CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT,
// TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
#[rustfmt::skip]
const CONFIGURATION_DESCRIPTOR: [u8; 227] = [
    0x09, 0x02, 0xe3, 0x00, 0x04, 0x01, 0x00, 0xc0, 0xfa,
    0x09, 0x04, 0x00, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00,
    0x0a, 0x24, 0x01, 0x00, 0x01, 0x49, 0x00, 0x02, 0x01, 0x02,
    0x0c, 0x24, 0x02, 0x01, 0x01, 0x01, 0x06, 0x04, 0x33, 0x00, 0x00, 0x00,
    0x0c, 0x24, 0x06, 0x02, 0x01, 0x01, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x09, 0x24, 0x03, 0x03, 0x01, 0x03, 0x04, 0x02, 0x00,
    0x0c, 0x24, 0x02, 0x04, 0x02, 0x04, 0x03, 0x02, 0x03, 0x00, 0x00, 0x00,
    0x09, 0x24, 0x06, 0x05, 0x04, 0x01, 0x03, 0x00, 0x00,
    0x09, 0x24, 0x03, 0x06, 0x01, 0x01, 0x01, 0x05, 0x00,
    0x09, 0x04, 0x01, 0x00, 0x00, 0x01, 0x02, 0x00, 0x00,
    0x09, 0x04, 0x01, 0x01, 0x01, 0x01, 0x02, 0x00, 0x00,
    0x07, 0x24, 0x01, 0x01, 0x01, 0x01, 0x00,
    0x0b, 0x24, 0x02, 0x01, 0x04, 0x02, 0x10, 0x01, 0x80, 0xbb, 0x00,
    0x09, 0x05, 0x01, 0x09, 0x88, 0x01, 0x04, 0x00, 0x00,
    0x07, 0x25, 0x01, 0x00, 0x00, 0x00, 0x00,
    0x09, 0x04, 0x02, 0x00, 0x00, 0x01, 0x02, 0x00, 0x00,
    0x09, 0x04, 0x02, 0x01, 0x01, 0x01, 0x02, 0x00, 0x00,
    0x07, 0x24, 0x01, 0x06, 0x01, 0x01, 0x00,
    0x0b, 0x24, 0x02, 0x01, 0x02, 0x02, 0x10, 0x01, 0x80, 0xbb, 0x00,
    0x09, 0x05, 0x82, 0x05, 0xc4, 0x00, 0x04, 0x00, 0x00,
    0x07, 0x25, 0x01, 0x00, 0x00, 0x00, 0x00,
    0x09, 0x04, 0x03, 0x00, 0x02, 0x03, 0x00, 0x00, 0x00,
    0x09, 0x21, 0x11, 0x01, 0x00, 0x01, 0x22, 0x10, 0x01,
    0x07, 0x05, 0x84, 0x03, 0x40, 0x00, 0x06,
    0x07, 0x05, 0x03, 0x03, 0x40, 0x00, 0x06,
];

#[derive(Debug, PartialEq)]
pub enum Event {
    HidOutput(Vec<u8>),
    /// Stereo 48 kHz S16LE, the actuator channels 3 and 4
    HapticsPcm(Vec<u8>),
    /// The speaker channels 1 and 2, and the owner when the URB was received
    SpeakerPcm(Vec<u8>, u64),
}

struct Urb {
    sequence: u32,
    input: bool,
    endpoint: u32,
    length: u32,
    start_frame: u32,
    packet_count: u32,
    setup: [u8; 8],
    /// Isochronous (offset, length)
    packets: Vec<(u32, u32)>,
    data: Vec<u8>,
    due: Option<Instant>,
    speaker_incarnation: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Connected,
    Imported,
    /// The connection closes once the output is sent
    Finished,
    Failed,
}

pub struct Session {
    slot: u8,
    phase: Phase,
    configuration: u8,
    alternate: [u8; 4],
    alternate_explicit: [bool; 4],
    idle: u8,
    protocol: u8,
    mute: [u8; 2],
    volume: [[i16; 5]; 2],
    received: Vec<u8>,
    /// The leading incomplete record of a feed keeps its own, later ones belong to the next
    received_incarnation: u64,
    transmit: Vec<u8>,
    events: Vec<Event>,
    pending: VecDeque<Urb>,
    next_hid: Option<Instant>,
    next_microphone: Option<Instant>,
    next_audio: Option<Instant>,
    epoch: Instant,
}

pub fn get_bus_id(slot: u8) -> String {
    format!("1-{}", slot + 1)
}

fn write_fixed(out: &mut Vec<u8>, text: &str, size: usize) {
    out.extend_from_slice(text.as_bytes());
    out.resize(out.len() - text.len() + size, 0);
}

fn write_words(out: &mut Vec<u8>, words: &[u32]) {
    out.extend(words.iter().flat_map(|word| word.to_be_bytes()));
}

fn read_word(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

impl Session {
    pub fn new(slot: u8) -> Session {
        Session {
            slot,
            phase: Phase::Connected,
            configuration: 0,
            alternate: [0; 4],
            alternate_explicit: [false; 4],
            idle: 0,
            protocol: 1,
            mute: [0; 2],
            volume: [[0; 5]; 2],
            received: Vec::new(),
            received_incarnation: 0,
            transmit: Vec::new(),
            events: Vec::new(),
            pending: VecDeque::new(),
            next_hid: None,
            next_microphone: None,
            next_audio: None,
            epoch: Instant::now(),
        }
    }

    pub fn is_imported(&self) -> bool {
        self.phase == Phase::Imported
    }

    pub fn is_finished(&self) -> bool {
        matches!(self.phase, Phase::Finished | Phase::Failed)
    }

    pub fn take_output(&mut self) -> Vec<u8> {
        mem::take(&mut self.transmit)
    }

    pub fn take_events(&mut self) -> Vec<Event> {
        mem::take(&mut self.events)
    }

    fn fail(&mut self) {
        self.phase = Phase::Failed;
        self.received.clear();
        self.pending.clear();
    }

    /// The incarnation is the speaker's owner from before the bytes were received. False once the
    /// connection failed.
    pub fn feed(
        &mut self,
        bytes: &[u8],
        incarnation: u64,
        report: &[u8; 64],
        now: Instant,
    ) -> bool {
        if self.is_finished() || bytes.len() > MAX_BUFFER - self.received.len() {
            self.fail();
            return false;
        }
        if self.received.is_empty() {
            self.received_incarnation = incarnation;
        }
        self.received.extend_from_slice(bytes);
        while !self.is_finished() {
            let Some(length) = self.parse(report, now) else {
                break;
            };
            self.received.drain(..length);
            self.received_incarnation = incarnation;
            if self.transmit.len() > MAX_BUFFER {
                self.fail();
            }
        }
        self.phase != Phase::Failed
    }

    /// Handles the first record, and returns its size once it is complete
    fn parse(&mut self, report: &[u8; 64], now: Instant) -> Option<usize> {
        if self.phase == Phase::Connected {
            return self.parse_operation();
        }
        if self.received.len() < HEADER_SIZE {
            return None;
        }
        let word = |at| read_word(&self.received, at);
        let sequence = word(4);
        match word(0) {
            2 => {
                let victim = word(20);
                let found = self.pending.iter().position(|urb| urb.sequence == victim);
                let status = found.map_or(0, |index| {
                    self.pending.remove(index);
                    CANCELED
                });
                write_words(&mut self.transmit, &[4, sequence, 0, 0, 0, status as u32]);
                self.transmit.resize(self.transmit.len() + 24, 0);
                return Some(HEADER_SIZE);
            }
            1 if word(8) == (1 << 16 | (u32::from(self.slot) + 1)) => {}
            _ => {
                self.fail();
                return None;
            }
        }
        let (direction, endpoint, length) = (word(12), word(16), word(24));
        let (start_frame, packet_count) = (word(28), word(32));
        if direction > 1
            || endpoint > 15
            || length > 256 * 1024
            || (packet_count != NOT_ISOCHRONOUS && packet_count > 1024)
        {
            self.fail();
            return None;
        }
        let data_end = HEADER_SIZE + if direction == 0 { length as usize } else { 0 };
        let end = data_end
            + if packet_count == NOT_ISOCHRONOUS {
                0
            } else {
                packet_count as usize * 16
            };
        if self.received.len() < end {
            return None;
        }
        let mut packets = Vec::new();
        let mut packets_end = 0;
        for packet in self.received[data_end..end].chunks_exact(16) {
            let (offset, size) = (read_word(packet, 0), read_word(packet, 4));
            if offset < packets_end || offset > length || size > length - offset {
                self.fail();
                return None;
            }
            packets_end = offset + size;
            packets.push((offset, size));
        }
        if self.pending.iter().any(|urb| urb.sequence == sequence) {
            self.fail();
            return None;
        }
        let mut setup = [0; 8];
        setup.copy_from_slice(&self.received[40..HEADER_SIZE]);
        let urb = Urb {
            sequence,
            input: direction == 1,
            endpoint,
            length,
            start_frame,
            packet_count,
            setup,
            packets,
            data: self.received[HEADER_SIZE..data_end].to_vec(),
            due: None,
            speaker_incarnation: self.received_incarnation,
        };
        self.submit(urb, report, now);
        Some(end)
    }

    fn parse_operation(&mut self) -> Option<usize> {
        if self.received.len() < 8 {
            return None;
        }
        let operation = read_word(&self.received, 0);
        if operation >> 16 != u32::from(VERSION) || read_word(&self.received, 4) != 0 {
            self.fail();
            return None;
        }
        match operation as u16 {
            // OP_REQ_DEVLIST
            0x8005 => {
                self.write_operation(5, 0);
                write_words(&mut self.transmit, &[1]);
                self.write_device();
                self.transmit
                    .extend_from_slice(&[1, 1, 0, 0, 1, 2, 0, 0, 1, 2, 0, 0, 3, 0, 0, 0]);
                self.phase = Phase::Finished;
                None
            }
            // OP_REQ_IMPORT
            0x8003 => {
                let bus_id = self.received.get(8..40)?;
                let length = bus_id.iter().position(|c| *c == 0);
                if length.map(|length| &bus_id[..length]) != Some(get_bus_id(self.slot).as_bytes())
                {
                    // ST_NODEV
                    self.write_operation(3, 4);
                    self.phase = Phase::Finished;
                    return None;
                }
                self.write_operation(3, 0);
                self.write_device();
                self.phase = Phase::Imported;
                // usbip-win2 can consume configuration/interface selection locally. Its first
                // endpoint URB is authoritative until it forwards an explicit
                // SET_CONFIGURATION/SET_INTERFACE request.
                self.configuration = 1;
                Some(40)
            }
            _ => {
                self.fail();
                None
            }
        }
    }

    fn write_operation(&mut self, operation: u16, status: u32) {
        let version = u32::from(VERSION) << 16 | u32::from(operation);
        write_words(&mut self.transmit, &[version, status]);
    }

    fn write_device(&mut self) {
        let path = format!("/vibeshine/dualsense/{}", self.slot);
        write_fixed(&mut self.transmit, &path, 256);
        write_fixed(&mut self.transmit, &get_bus_id(self.slot), 32);
        // The bus, the device, high speed, the vendor and product
        let device = u32::from(self.slot) + 1;
        write_words(&mut self.transmit, &[1, device, 3, 0x054c_0ce6]);
        self.transmit.extend_from_slice(&[1, 0, 0, 0, 0, 1, 1, 4]);
    }

    fn reply(&mut self, urb: &Urb, status: i32, data: &[u8]) {
        let length = match (status, urb.input) {
            (0, true) => data.len() as u32,
            (0, false) => urb.length,
            _ => 0,
        };
        let (start_frame, packet_count) = if urb.packets.is_empty() {
            (0, NOT_ISOCHRONOUS)
        } else {
            (urb.start_frame, urb.packet_count)
        };
        let errors = if status == 0 {
            0
        } else {
            urb.packets.len() as u32
        };
        write_words(
            &mut self.transmit,
            &[
                3,
                urb.sequence,
                0,
                0,
                0,
                status as u32,
                length,
                start_frame,
                packet_count,
                errors,
                0,
                0,
            ],
        );
        if urb.input && status == 0 {
            self.transmit.extend_from_slice(data);
        }
        for &(offset, size) in &urb.packets {
            let actual = match (status, urb.input) {
                (0, true) => size.min(192),
                (0, false) => size,
                _ => 0,
            };
            write_words(&mut self.transmit, &[offset, size, actual, status as u32]);
        }
    }

    fn submit(&mut self, mut urb: Urb, report: &[u8; 64], now: Instant) {
        let isochronous = !urb.packets.is_empty();
        if urb.endpoint == 0 && !isochronous {
            return self.control(&urb, report);
        }
        if self.configuration == 0 {
            return self.reply(&urb, STALL, &[]);
        }
        let interface = match (urb.endpoint, urb.input, isochronous) {
            (3, false, false) if urb.length <= 64 => {
                self.reply(&urb, 0, &[]);
                if !urb.data.is_empty() {
                    self.events.push(Event::HidOutput(urb.data));
                }
                return;
            }
            (4, true, false) => {
                if urb.length == 0 {
                    self.reply(&urb, 0, &[]);
                } else if self.pending.len() >= 64 {
                    self.reply(&urb, NO_MEMORY, &[]);
                } else {
                    self.pending.push_back(urb);
                }
                return;
            }
            (1, false, true) => 1,
            (2, true, true) => 2,
            _ => return self.reply(&urb, STALL, &[]),
        };
        let (max_packet, frame) = if interface == 1 { (392, 8) } else { (196, 4) };
        if (self.alternate_explicit[interface] && self.alternate[interface] == 0)
            || urb
                .packets
                .iter()
                .any(|(_, size)| *size > max_packet || size % frame != 0)
        {
            return self.reply(&urb, STALL, &[]);
        }
        if self.pending.len() >= 64 {
            return self.reply(&urb, NO_MEMORY, &[]);
        }
        self.alternate[interface] = 1;
        let cursor = if interface == 1 {
            &mut self.next_audio
        } else {
            &mut self.next_microphone
        };
        // Preserve the audio clock through normal wake/network jitter. Re-anchor after a real
        // stream pause, rather than accumulating a late wake in every 1 ms packet interval and
        // slowing the nominal 48 kHz sample clock.
        let start = cursor
            .filter(|cursor| *cursor + Duration::from_millis(50) >= now)
            .unwrap_or(now);
        let due = start + Duration::from_millis(urb.packet_count.into());
        *cursor = Some(due);
        urb.due = Some(due);
        // Concurrent speaker and microphone URBs occupy the same USB frames
        urb.start_frame = due.saturating_duration_since(self.epoch).as_millis() as u32;
        self.pending.push_back(urb);
    }

    /// Completes the URBs that are due, with the current input report
    pub fn poll(&mut self, report: &[u8; 64], now: Instant) {
        let mut index = 0;
        while !self.is_finished() && index < self.pending.len() {
            let due = if self.pending[index].endpoint == 4 {
                self.next_hid
            } else {
                self.pending[index].due
            };
            if due.is_some_and(|due| now < due) {
                index += 1;
                continue;
            }
            let Some(urb) = self.pending.remove(index) else {
                break;
            };
            if urb.endpoint == 4 {
                self.reply(&urb, 0, &report[..report.len().min(urb.length as usize)]);
                self.next_hid = Some(now + Duration::from_millis(4));
            } else if urb.input {
                let size: u32 = urb.packets.iter().map(|(_, size)| size.min(&192)).sum();
                self.reply(&urb, 0, &vec![0; size as usize]);
            } else {
                let (mut speaker, mut haptics) = (Vec::new(), Vec::new());
                for &(offset, size) in &urb.packets {
                    let packet = &urb.data[offset as usize..(offset + size) as usize];
                    for frame in packet.chunks_exact(8) {
                        speaker.extend_from_slice(&frame[..4]);
                        haptics.extend_from_slice(&frame[4..]);
                    }
                }
                if !haptics.is_empty() {
                    self.events.push(Event::HapticsPcm(haptics));
                    self.events
                        .push(Event::SpeakerPcm(speaker, urb.speaker_incarnation));
                }
                self.reply(&urb, 0, &[]);
            }
            if self.transmit.len() > MAX_BUFFER {
                self.fail();
            }
        }
    }

    fn cancel_pending(&mut self, endpoint: Option<u32>) {
        let (canceled, kept): (VecDeque<_>, _) = mem::take(&mut self.pending)
            .into_iter()
            .partition(|urb| endpoint.is_none_or(|endpoint| urb.endpoint == endpoint));
        self.pending = kept;
        for urb in canceled {
            self.reply(&urb, CANCELED, &[]);
        }
    }

    fn control(&mut self, urb: &Urb, report: &[u8; 64]) {
        let [kind, code, ..] = urb.setup;
        let word = |at: usize| u16::from_le_bytes([urb.setup[at], urb.setup[at + 1]]);
        let (value, index, length) = (word(2), word(4), word(6));
        if (kind & 0x80 != 0) != urb.input || urb.length < u32::from(length) {
            return self.reply(urb, STALL, &[]);
        }
        let answer = if urb.input {
            self.read_control(kind, code, value, index, report)
        } else {
            let class_data = &urb.data[..length.into()];
            self.write_control(kind, code, value, index, &urb.data, class_data)
                .then(Vec::new)
        };
        match answer {
            Some(data) => self.reply(urb, 0, &data[..data.len().min(length.into())]),
            None => self.reply(urb, STALL, &[]),
        }
    }

    fn read_control(
        &self,
        kind: u8,
        code: u8,
        value: u16,
        index: u16,
        report: &[u8; 64],
    ) -> Option<Vec<u8>> {
        let [id, value_high] = value.to_le_bytes();
        let interface = index as u8;
        match (kind, code) {
            // GET_DESCRIPTOR
            (_, 6) if kind & 0x60 == 0 => match value_high {
                1 => Some(DEVICE_DESCRIPTOR.to_vec()),
                2 => Some(CONFIGURATION_DESCRIPTOR.to_vec()),
                3 => {
                    let text = match id {
                        0 => return Some(vec![4, 3, 9, 4]),
                        1 => "Sony Interactive Entertainment".to_owned(),
                        2 => "DualSense Wireless Controller".to_owned(),
                        3 => format!("VSDS5{}", self.slot),
                        _ => return None,
                    };
                    let mut descriptor = vec![text.len() as u8 * 2 + 2, 3];
                    descriptor.extend(text.bytes().flat_map(|c| [c, 0]));
                    Some(descriptor)
                }
                // DEVICE_QUALIFIER
                6 => Some(vec![10, 6, 0, 2, 0, 0, 0, 64, 1, 0]),
                // OTHER_SPEED_CONFIGURATION, with full-speed intervals
                7 => {
                    let mut other = CONFIGURATION_DESCRIPTOR;
                    other[1] = 7;
                    let mut offset = 0;
                    while offset < other.len() {
                        if other[offset + 1] == 5 {
                            let isochronous = other[offset + 3] & 3 == 1;
                            other[offset + 6] = if isochronous { 1 } else { 4 };
                        }
                        offset += usize::from(other[offset]);
                    }
                    Some(other.to_vec())
                }
                0x21 if interface == 3 => Some(CONFIGURATION_DESCRIPTOR[204..213].to_vec()),
                0x22 if interface == 3 => Some(REPORT_DESCRIPTOR.to_vec()),
                _ => None,
            },
            // GET_STATUS
            (_, 0) if kind & 0x60 == 0 => Some(vec![u8::from(kind & 0x1F == 0), 0]),
            (0x80, 8) => Some(vec![self.configuration]),
            (0x81, 10) => Some(vec![*self.alternate.get(usize::from(index))?]),
            // GET_REPORT, GET_IDLE and GET_PROTOCOL
            (0xA1, 1) if index == 3 && value == 0x0101 => Some(report.to_vec()),
            (0xA1, 1) if index == 3 && value_high == 3 => {
                get_feature(id, &[self.slot, 0x53, 0x50, 0x47, 0x56, 0x02])
            }
            (0xA1, 2) if index == 3 => Some(vec![self.idle]),
            (0xA1, 3) if index == 3 => Some(vec![self.protocol]),
            // The sampling frequency of both audio endpoints is fixed at 48 kHz
            (0xA2, 0x81..=0x84) if matches!(index, 1 | 0x82) && value == 0x0100 => {
                Some(vec![0x80, 0xbb, 0x00])
            }
            (0xA1, 0x81..=0x84) => {
                let (unit, channel) = find_feature_unit(index, id)?;
                match (value_high, code) {
                    (1, 0x81) if channel == 0 => Some(vec![self.mute[unit]]),
                    (2, _) => {
                        let amount = match (code, unit) {
                            (0x81, _) => self.volume[unit][channel],
                            (0x82, 0) => -25600,
                            (0x83, 1) => 12288,
                            (0x84, 0) => 256,
                            (0x84, _) => 122,
                            _ => 0,
                        };
                        Some(amount.to_le_bytes().to_vec())
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn write_control(
        &mut self,
        kind: u8,
        code: u8,
        value: u16,
        index: u16,
        data: &[u8],
        class_data: &[u8],
    ) -> bool {
        let [id, value_high] = value.to_le_bytes();
        match (kind, code) {
            // usbip-win2 forwards hub PORT_RESET as a synthetic setup request. The imported
            // composite remains selected after the virtual bus reset.
            (0x23, 3) if value == 4 => {
                self.next_hid = None;
                self.select_configuration(1);
            }
            // SET_CONFIGURATION
            (0, 9) if value <= 1 => self.select_configuration(id),
            // SET_INTERFACE
            (1, 11) if index < 4 && value <= u16::from(matches!(index, 1 | 2)) => {
                self.alternate[usize::from(index)] = id;
                self.alternate_explicit[usize::from(index)] = true;
                if id == 0 && matches!(index, 1 | 2) {
                    if index == 1 {
                        self.next_audio = None;
                    } else {
                        self.next_microphone = None;
                    }
                    self.cancel_pending(Some(index.into()));
                }
            }
            // CLEAR_FEATURE, SET_FEATURE and SET_ADDRESS
            (_, 1 | 3 | 5) if kind & 0x60 == 0 => {}
            // SET_REPORT. Some callers put the report ID only in wValue.
            (0x21, 9) if index == 3 && value == 0x0202 && data.len() == 47 => {
                self.events
                    .push(Event::HidOutput([&[id][..], data].concat()));
            }
            (0x21, 9)
                if index == 3
                    && matches!(value_high, 2 | 3)
                    && data.len() <= 64
                    && data.first() == Some(&id) =>
            {
                if value_high == 2 {
                    self.events.push(Event::HidOutput(data.to_vec()));
                }
            }
            // SET_IDLE and SET_PROTOCOL
            (0x21, 10) if index == 3 => self.idle = value_high,
            (0x21, 11) if index == 3 && value <= 1 => self.protocol = id,
            (0x22, 1) if matches!(index, 1 | 0x82) && value == 0x0100 => {
                return class_data == [0x80, 0xbb, 0x00];
            }
            (0x21, 1) => match (find_feature_unit(index, id), value_high, class_data) {
                (Some((unit, 0)), 1, [mute]) => self.mute[unit] = u8::from(*mute != 0),
                (Some((unit, channel)), 2, [low, high]) => {
                    self.volume[unit][channel] = i16::from_le_bytes([*low, *high]);
                }
                _ => return false,
            },
            _ => return false,
        }
        true
    }

    fn select_configuration(&mut self, configuration: u8) {
        self.configuration = configuration;
        self.alternate = [0; 4];
        self.alternate_explicit = [false; 4];
        self.next_audio = None;
        self.next_microphone = None;
        self.cancel_pending(None);
    }
}

/// The mute/volume controls of the speaker and haptics (0) or the microphone (1), and the channel
fn find_feature_unit(index: u16, channel: u8) -> Option<(usize, usize)> {
    let (unit, channels) = match index {
        0x0200 => (0, 4),
        0x0500 => (1, 2),
        _ => return None,
    };
    (channel <= channels).then_some((unit, channel.into()))
}
