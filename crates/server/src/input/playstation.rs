//! PlayStation controllers on uhid, or on Vibeshine's USB driver for a DualSense with audio

use std::fs::File;
use std::io::{self, PipeReader, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use log::{debug, warn};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::ioctl::{NoArg, Setter, ioctl, opcode};

use super::GamepadState;
use super::dualsense::{self, Output, Sensors};
use super::feedback::{Admission, Message, Queue};
use super::gamepad::{
    self, Arrival, MotionKind, Packetizer, PadTouch, Touch, capabilities, normalize_touch, to_milli,
};
use super::linux::{Worker, name_device};
use crate::settings;

pub const GADGET_PATH: &str = "/dev/vibeshine-ds5";

#[rustfmt::skip]
const DS4_REPORT_DESCRIPTOR: [u8; 507] = [
    0x05, 0x01, 0x09, 0x05, 0xa1, 0x01, 0x85, 0x01, 0x09, 0x30, 0x09, 0x31, 0x09, 0x32, 0x09, 0x35,
    0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x04, 0x81, 0x02, 0x09, 0x39, 0x15, 0x00, 0x25,
    0x07, 0x35, 0x00, 0x46, 0x3b, 0x01, 0x65, 0x14, 0x75, 0x04, 0x95, 0x01, 0x81, 0x42, 0x65, 0x00,
    0x05, 0x09, 0x19, 0x01, 0x29, 0x0e, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x0e, 0x81, 0x02,
    0x06, 0x00, 0xff, 0x09, 0x20, 0x75, 0x06, 0x95, 0x01, 0x15, 0x00, 0x25, 0x3f, 0x81, 0x02, 0x05,
    0x01, 0x09, 0x33, 0x09, 0x34, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x02, 0x81, 0x02,
    0x06, 0x00, 0xff, 0x09, 0x21, 0x95, 0x36, 0x81, 0x02, 0x85, 0x05, 0x09, 0x22, 0x95, 0x1f, 0x91,
    0x02, 0x85, 0x04, 0x09, 0x23, 0x95, 0x24, 0xb1, 0x02, 0x85, 0x02, 0x09, 0x24, 0x95, 0x24, 0xb1,
    0x02, 0x85, 0x08, 0x09, 0x25, 0x95, 0x03, 0xb1, 0x02, 0x85, 0x10, 0x09, 0x26, 0x95, 0x04, 0xb1,
    0x02, 0x85, 0x11, 0x09, 0x27, 0x95, 0x02, 0xb1, 0x02, 0x85, 0x12, 0x06, 0x02, 0xff, 0x09, 0x21,
    0x95, 0x0f, 0xb1, 0x02, 0x85, 0x13, 0x09, 0x22, 0x95, 0x16, 0xb1, 0x02, 0x85, 0x14, 0x06, 0x05,
    0xff, 0x09, 0x20, 0x95, 0x10, 0xb1, 0x02, 0x85, 0x15, 0x09, 0x21, 0x95, 0x2c, 0xb1, 0x02, 0x06,
    0x80, 0xff, 0x85, 0x80, 0x09, 0x20, 0x95, 0x06, 0xb1, 0x02, 0x85, 0x81, 0x09, 0x21, 0x95, 0x06,
    0xb1, 0x02, 0x85, 0x82, 0x09, 0x22, 0x95, 0x05, 0xb1, 0x02, 0x85, 0x83, 0x09, 0x23, 0x95, 0x01,
    0xb1, 0x02, 0x85, 0x84, 0x09, 0x24, 0x95, 0x04, 0xb1, 0x02, 0x85, 0x85, 0x09, 0x25, 0x95, 0x06,
    0xb1, 0x02, 0x85, 0x86, 0x09, 0x26, 0x95, 0x06, 0xb1, 0x02, 0x85, 0x87, 0x09, 0x27, 0x95, 0x23,
    0xb1, 0x02, 0x85, 0x88, 0x09, 0x28, 0x95, 0x3f, 0xb1, 0x02, 0x85, 0x89, 0x09, 0x29, 0x95, 0x02,
    0xb1, 0x02, 0x85, 0x90, 0x09, 0x30, 0x95, 0x05, 0xb1, 0x02, 0x85, 0x91, 0x09, 0x31, 0x95, 0x03,
    0xb1, 0x02, 0x85, 0x92, 0x09, 0x32, 0x95, 0x03, 0xb1, 0x02, 0x85, 0x93, 0x09, 0x33, 0x95, 0x0c,
    0xb1, 0x02, 0x85, 0x94, 0x09, 0x34, 0x95, 0x3f, 0xb1, 0x02, 0x85, 0xa0, 0x09, 0x40, 0x95, 0x06,
    0xb1, 0x02, 0x85, 0xa1, 0x09, 0x41, 0x95, 0x01, 0xb1, 0x02, 0x85, 0xa2, 0x09, 0x42, 0x95, 0x01,
    0xb1, 0x02, 0x85, 0xa3, 0x09, 0x43, 0x95, 0x30, 0xb1, 0x02, 0x85, 0xa4, 0x09, 0x44, 0x95, 0x0d,
    0xb1, 0x02, 0x85, 0xf0, 0x09, 0x47, 0x95, 0x3f, 0xb1, 0x02, 0x85, 0xf1, 0x09, 0x48, 0x95, 0x3f,
    0xb1, 0x02, 0x85, 0xf2, 0x09, 0x49, 0x95, 0x0f, 0xb1, 0x02, 0x85, 0xa7, 0x09, 0x4a, 0x95, 0x01,
    0xb1, 0x02, 0x85, 0xa8, 0x09, 0x4b, 0x95, 0x01, 0xb1, 0x02, 0x85, 0xa9, 0x09, 0x4c, 0x95, 0x08,
    0xb1, 0x02, 0x85, 0xaa, 0x09, 0x4e, 0x95, 0x01, 0xb1, 0x02, 0x85, 0xab, 0x09, 0x4f, 0x95, 0x39,
    0xb1, 0x02, 0x85, 0xac, 0x09, 0x50, 0x95, 0x39, 0xb1, 0x02, 0x85, 0xad, 0x09, 0x51, 0x95, 0x0b,
    0xb1, 0x02, 0x85, 0xae, 0x09, 0x52, 0x95, 0x01, 0xb1, 0x02, 0x85, 0xaf, 0x09, 0x53, 0x95, 0x02,
    0xb1, 0x02, 0x85, 0xb0, 0x09, 0x54, 0x95, 0x3f, 0xb1, 0x02, 0x85, 0xe0, 0x09, 0x57, 0x95, 0x02,
    0xb1, 0x02, 0x85, 0xb3, 0x09, 0x55, 0x95, 0x3f, 0xb1, 0x02, 0x85, 0xb4, 0x09, 0x55, 0x95, 0x3f,
    0xb1, 0x02, 0x85, 0xb5, 0x09, 0x56, 0x95, 0x3f, 0xb1, 0x02, 0x85, 0xd0, 0x09, 0x58, 0x95, 0x3f,
    0xb1, 0x02, 0x85, 0xd4, 0x09, 0x59, 0x95, 0x3f, 0xb1, 0x02, 0xc0,
];

/// Zero bias, 16 gyroscope counts per degree/s and 8192 accelerometer counts per g. USB
/// interleaves each gyroscope axis's positive and negative endpoints, Bluetooth does not.
const DS4_CALIBRATION: [u8; 37] = [
    0x02, 0, 0, 0, 0, 0, 0, 0, 0x20, 0, 0xe0, 0, 0x20, 0, 0xe0, 0, 0x20, 0, 0xe0, 0, 2, 0, 2, 0,
    0x20, 0, 0xe0, 0, 0x20, 0, 0xe0, 0, 0x20, 0, 0xe0, 0, 0,
];

#[repr(C)]
struct GadgetCreate {
    slot: u32,
    address: [u8; 6],
    reserved: [u8; 2],
}

struct State {
    input: GamepadState,
    sensors: Sensors,
    /// Of a DualShock 4's reports
    count: u8,
}

struct Device {
    file: File,
    is_gadget: bool,
    is_dualsense: bool,
    /// Least significant octet first
    address: [u8; 6],
    created: Instant,
    state: Mutex<State>,
}

pub struct Playstation {
    /// Goes before the device does
    _worker: Worker,
    device: Arc<Device>,
    pub is_dualsense: bool,
}

impl Playstation {
    pub fn create(
        is_dualsense: bool,
        id: u8,
        arrival: &Arrival,
        queue: Queue,
    ) -> io::Result<Playstation> {
        // The kernel refuses a second controller with the same address
        let is_random = is_dualsense && settings::get().input.ds5_inputtino_randomize_mac;
        let address = match (is_random, is_dualsense) {
            (true, _) => rand::random::<[u8; 6]>(),
            (_, true) => [0x02, 0, 0, 0, 0, id],
            (_, false) => [0x02, 0, 0, 0x04, 0, id],
        };
        let uniq = address.map(|octet| format!("{octet:02x}")).join(":");
        let gadget = if is_dualsense {
            open_gadget(address)
        } else {
            None
        };
        let is_gadget = gadget.is_some();
        let file = match gadget {
            Some(file) => file,
            None if is_dualsense => create_uhid(
                "Sunshine PS5 (virtual) pad",
                if is_random {
                    "INPUTTINO_USB_LINK"
                } else {
                    &uniq
                },
                &uniq,
                [0x054C, 0x0CE6, 0x8111],
                &dualsense::REPORT_DESCRIPTOR,
            )?,
            None => create_uhid(
                "Sunshine PS4 (virtual) pad",
                "VIBESHINE_UHID_DS4",
                &uniq,
                [0x054C, 0x05C4, 0x0100],
                &DS4_REPORT_DESCRIPTOR,
            )?,
        };
        let mut wire_address = address;
        wire_address.reverse();
        let mut sensors = Sensors::default();
        // Clients that don't report it must not cause low battery warnings
        sensors.set_battery(gamepad::BATTERY_FULL, 100);
        let device = Arc::new(Device {
            file,
            is_gadget,
            is_dualsense,
            address: wire_address,
            created: Instant::now(),
            state: Mutex::new(State {
                input: GamepadState::default(),
                sensors,
                count: 0,
            }),
        });
        // Asked for even if the client announced no sensors
        for kind in [gamepad::MOTION_ACCELEROMETER, gamepad::MOTION_GYROSCOPE] {
            let message = Message::RequestMotion { kind, rate: 100 };
            queue.raise(arrival.controller, &message);
        }
        let mut feedback = Feedback {
            queue,
            controller: arrival.controller,
            output: Output::default(),
            haptics: (arrival.capabilities & capabilities::HAPTICS_PCM != 0)
                .then(Packetizer::default),
            haptics_sequence: 0,
            pcm_rumble: [0; 2],
            last_rumble: None,
        };
        let worker = {
            let device = device.clone();
            Worker::spawn(move |stop| device.run(&stop, &mut feedback))?
        };
        Ok(Playstation {
            _worker: worker,
            device,
            is_dualsense,
        })
    }

    /// A DualShock 4's reports are timed, so its changes go out with the next one
    fn change(&self, change: impl FnOnce(&mut State)) {
        let mut state = self.device.lock();
        change(&mut state);
        if self.is_dualsense {
            self.device.send_report(&mut state);
        }
    }

    pub fn update(&self, input: GamepadState) {
        self.change(|state| state.input = input);
    }

    pub fn touch(&self, touch: &Touch) {
        if touch.pointer_id > 1 {
            return;
        }
        // The report encoder scales to a DualSense's touchpad of 1920x1080
        let height = if self.is_dualsense {
            1.0
        } else {
            942.0 / 1080.0
        };
        let touch = PadTouch {
            contact: touch.pointer_id as u8,
            event: if touch.pressure > 0.5 {
                gamepad::TOUCH_DOWN
            } else {
                gamepad::TOUCH_UP
            },
            x: normalize_touch(touch.x),
            y: normalize_touch(touch.y * height),
            pressure: normalize_touch(touch.pressure),
        };
        self.change(|state| {
            state.sensors.touch(&touch);
        });
    }

    /// In m/s^2 or degrees/s
    pub fn set_motion(&self, kind: MotionKind, motion: [f32; 3]) {
        let milli = motion.map(|value| to_milli(if value.is_finite() { value } else { 0.0 }));
        self.change(|state| state.sensors.set_motion(kind, milli));
    }

    pub fn set_battery(&self, battery: u8, percentage: u8) {
        if percentage != gamepad::BATTERY_PERCENTAGE_UNKNOWN
            && matches!(
                battery,
                gamepad::BATTERY_CHARGING | gamepad::BATTERY_DISCHARGING | gamepad::BATTERY_FULL
            )
        {
            self.change(|state| state.sensors.set_battery(battery, percentage));
        }
    }
}

/// The USB driver has a slot for each of four controllers
fn open_gadget(address: [u8; 6]) -> Option<File> {
    let file = File::options()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(GADGET_PATH)
        .inspect_err(|e| debug!("Couldn't open the DualSense USB driver: {e}"))
        .ok()?;
    let request = GadgetCreate {
        slot: u32::from(address[5] % 4),
        address,
        reserved: [0; 2],
    };
    const CREATE: rustix::ioctl::Opcode = opcode::write::<GadgetCreate>(0xB5, 1);
    unsafe { ioctl(&file, Setter::<CREATE, _>::new(request)) }
        .inspect_err(|e| warn!("Couldn't create a DualSense on the USB driver: {e}"))
        .ok()?;
    Some(file)
}

fn create_uhid(
    name: &str,
    phys: &str,
    uniq: &str,
    ids: [u32; 3],
    descriptor: &[u8],
) -> io::Result<File> {
    const UHID_CREATE2: u32 = 11;
    const BUS_USB: u16 = 3;
    const COUNTRY: u32 = 0;
    let mut event = UHID_CREATE2.to_ne_bytes().to_vec();
    for (text, size) in [(name_device(name).as_str(), 128), (phys, 64), (uniq, 64)] {
        let end = event.len() + size;
        event.extend(text.bytes().take(size - 1));
        event.resize(end, 0);
    }
    event.extend((descriptor.len() as u16).to_ne_bytes());
    event.extend(BUS_USB.to_ne_bytes());
    for value in ids.into_iter().chain([COUNTRY]) {
        event.extend(value.to_ne_bytes());
    }
    event.extend(descriptor);
    let mut file = File::options().read(true).write(true).open("/dev/uhid")?;
    // The kernel takes what is missing of an event as zeroes
    file.write_all(&event)?;
    Ok(file)
}

impl Device {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn write(&self, message: &[u8]) {
        if let Err(e) = (&self.file).write_all(message) {
            debug!("Couldn't write to a virtual PlayStation controller: {e}");
        }
    }

    fn send_report(&self, state: &mut State) {
        const UHID_INPUT2: u32 = 12;
        let mut report = state.sensors.encode_input(&state.input);
        if self.is_dualsense {
            // The sensor clock runs at 0.33 us ticks
            let timestamp = (self.created.elapsed().as_nanos() / 333) as u32;
            report[28..32].copy_from_slice(&timestamp.to_le_bytes());
            // Connected to USB, with the microphone muted
            report[54] = 0x0C;
        } else {
            state.count = state.count.wrapping_add(1);
            report = encode_ds4(&report, state.count, self.created.elapsed());
        }
        if self.is_gadget {
            self.write(&report);
        } else {
            let header = UHID_INPUT2.to_ne_bytes();
            let size = (report.len() as u16).to_ne_bytes();
            self.write(&[&header[..], &size, &report].concat());
        }
    }

    /// Readers expect frequent reports even if nothing changes
    fn run(&self, stop: &PipeReader, feedback: &mut Feedback) {
        let interval = Duration::from_millis(if self.is_dualsense { 10 } else { 4 });
        let mut next = Instant::now();
        loop {
            let now = Instant::now();
            if now >= next {
                self.send_report(&mut self.lock());
                next = (next + interval).max(now);
            }
            let timeout = next.saturating_duration_since(now);
            let timeout = Timespec {
                tv_sec: 0,
                tv_nsec: timeout.subsec_nanos().into(),
            };
            let mut fds = [
                PollFd::new(&self.file, PollFlags::IN),
                PollFd::new(stop, PollFlags::IN),
            ];
            match poll(&mut fds, Some(&timeout)) {
                Err(Errno::INTR) => continue,
                Err(e) => {
                    warn!("Couldn't wait for a virtual PlayStation controller: {e}");
                    return;
                }
                Ok(_) => {}
            }
            if !fds[1].revents().is_empty() {
                return;
            }
            let ready = fds[0].revents();
            if ready.intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL) {
                warn!("A virtual PlayStation controller went away");
                return;
            }
            if !ready.contains(PollFlags::IN) {
                continue;
            }
            // Larger than any event
            let mut event = [0; 8192];
            match (&self.file).read(&mut event) {
                Ok(length) if self.is_gadget => feedback.receive_gadget(&event[..length]),
                Ok(length) => self.receive_uhid(&event[..length], feedback),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => {
                    warn!("Couldn't read from a virtual PlayStation controller: {e}");
                    return;
                }
            }
        }
    }

    fn receive_uhid(&self, event: &[u8], feedback: &mut Feedback) {
        const UHID_OUTPUT: u32 = 6;
        const UHID_GET_REPORT: u32 = 9;
        const UHID_GET_REPORT_REPLY: u32 = 10;
        const UHID_SET_REPORT: u32 = 13;
        const UHID_SET_REPORT_REPLY: u32 = 14;
        const FEATURE_REPORT: u8 = 0;
        const OUTPUT_REPORT: u8 = 1;
        // struct uhid_event, whose reports have a fixed size of 4096
        if event.len() < 4108 {
            return;
        }
        let u16_at = |at| u16::from_ne_bytes([event[at], event[at + 1]]);
        let get_report = |at, size| &event[at..at + usize::from(u16_at(size)).min(4096)];
        let (id, number, kind) = (&event[4..8], event[8], event[9]);
        let error = libc::EINVAL as u16;
        match u32::from_ne_bytes([event[0], event[1], event[2], event[3]]) {
            UHID_OUTPUT => match get_report(4, 4100) {
                // SDL2 takes the controller for a Bluetooth one if its first report is late
                [0x31, report @ ..] if self.is_dualsense => {
                    // SDL2 puts the common payload after a byte with the second bit set,
                    // hid-playstation and libScePad after a sequence number and a tag of 0x10
                    let offset = match report {
                        [_, 0x10, ..] if report.len() >= 49 => 2,
                        [flags, ..] if flags & 0x02 != 0 => 1,
                        _ => 2,
                    };
                    if let Some(common) = report.get(offset..offset + 47) {
                        feedback.apply_output(&[&[2], common].concat(), true);
                    }
                }
                report => feedback.apply_output(report, self.is_dualsense),
            },
            UHID_GET_REPORT => {
                let report = match kind {
                    FEATURE_REPORT if self.is_dualsense => {
                        dualsense::get_feature(number, &self.address)
                    }
                    FEATURE_REPORT => get_ds4_feature(number, &self.address),
                    _ => None,
                };
                let error = if report.is_some() { 0 } else { error };
                let report = report.unwrap_or_default();
                let mut reply = UHID_GET_REPORT_REPLY.to_ne_bytes().to_vec();
                reply.extend(id);
                reply.extend(error.to_ne_bytes());
                reply.extend((report.len() as u16).to_ne_bytes());
                reply.extend(report);
                self.write(&reply);
            }
            UHID_SET_REPORT => {
                let report = get_report(12, 10);
                let is_accepted = match kind {
                    FEATURE_REPORT => is_sensor_command(number, report, self.is_dualsense),
                    OUTPUT_REPORT => {
                        let (output, size) = if self.is_dualsense { (2, 48) } else { (5, 32) };
                        number == output && report.len() >= size && report[0] == output
                    }
                    _ => false,
                };
                if is_accepted && kind == OUTPUT_REPORT {
                    feedback.apply_output(report, self.is_dualsense);
                }
                let error = if is_accepted { 0 } else { error };
                let mut reply = UHID_SET_REPORT_REPLY.to_ne_bytes().to_vec();
                reply.extend(id);
                reply.extend(error.to_ne_bytes());
                self.write(&reply);
            }
            _ => {}
        }
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        const UHID_DESTROY: u32 = 1;
        if self.is_gadget {
            const DESTROY: rustix::ioctl::Opcode = opcode::none(0xB5, 2);
            if let Err(e) = unsafe { ioctl(&self.file, NoArg::<DESTROY>::new()) } {
                warn!("Couldn't remove a DualSense from the USB driver: {e}");
            }
        } else {
            self.write(&UHID_DESTROY.to_ne_bytes());
        }
    }
}

/// From a DualSense's report, which has the same buttons, sensors and contacts in other places
fn encode_ds4(dualsense: &[u8; 64], count: u8, time: Duration) -> [u8; 64] {
    let mut report = [0; 64];
    report[0] = 1;
    report[1..5].copy_from_slice(&dualsense[1..5]);
    report[5..7].copy_from_slice(&dualsense[8..10]);
    report[7] = dualsense[10] & 0x03 | count << 2;
    report[8..10].copy_from_slice(&dualsense[5..7]);
    // In units of 5.333 us
    let timestamp = (time.as_nanos() * 3 / 16000) as u16;
    report[10..12].copy_from_slice(&timestamp.to_le_bytes());
    // The sensors' temperature
    report[12] = 25;
    report[13..25].copy_from_slice(&dualsense[16..28]);
    // A full DualSense battery is a flag, here it is level 11 on the cable
    report[30] = match dualsense[53] {
        0x2A => 0x1B,
        status => status,
    };
    // One report of contacts, and two unused ones
    report[33] = 1;
    report[34] = count;
    report[35..43].copy_from_slice(&dualsense[33..41]);
    for contact in [44, 48, 53, 57] {
        report[contact] = 0x80;
    }
    report
}

fn get_ds4_feature(id: u8, address: &[u8; 6]) -> Option<Vec<u8>> {
    match id {
        0x02 => Some(DS4_CALIBRATION.to_vec()),
        0x12 => {
            let mut pairing = vec![0; 16];
            pairing[0] = id;
            pairing[1..7].copy_from_slice(address);
            // libScePad reads these as part of the client's address
            pairing[7..10].copy_from_slice(&[0x08, 0x25, 0x00]);
            Some(pairing)
        }
        // The sensors are on
        0x14 => {
            let mut control = vec![0; 17];
            control[..2].copy_from_slice(&[id, 0x02]);
            Some(control)
        }
        0xA3 => {
            // Native games require the revision, little-endian at 35, to be at least 0x3100. The
            // build date and time stay empty.
            let mut firmware = vec![0; 49];
            for (at, value) in [
                (0, id),
                (34, 0x01),
                (36, 0x43),
                (37, 0x03),
                (41, 0x51),
                (43, 0x05),
                (46, 0x80),
                (47, 0x03),
            ] {
                firmware[at] = value;
            }
            Some(firmware)
        }
        _ => None,
    }
}

/// Native USB hosts turn the sensors on, which always are. Other commands are not supported.
fn is_sensor_command(id: u8, report: &[u8], is_dualsense: bool) -> bool {
    let (control, size) = if is_dualsense { (0x08, 48) } else { (0x14, 17) };
    id == control
        && report.len() >= size
        && report[..2] == [control, 0x02]
        && report[2..size].iter().all(|byte| *byte == 0)
}

struct Feedback {
    queue: Queue,
    controller: u16,
    output: Output,
    /// None if the client can't play samples
    haptics: Option<Packetizer>,
    haptics_sequence: u32,
    pcm_rumble: [u16; 2],
    /// Of the samples or an output report, whichever was sent last
    last_rumble: Option<[u16; 2]>,
}

impl Feedback {
    fn raise_rumble(&mut self, rumble: [u16; 2]) -> bool {
        let [low, high] = rumble;
        if self.last_rumble != Some(rumble)
            && !self
                .queue
                .raise(self.controller, &Message::Rumble { low, high })
        {
            return false;
        }
        self.last_rumble = Some(rumble);
        true
    }

    fn apply_output(&mut self, report: &[u8], is_dualsense: bool) {
        let change = if is_dualsense {
            self.output.apply(report)
        } else {
            let (Some(5), Some(flags)) = (
                report.first().filter(|_| report.len() >= 32),
                report
                    .get(1)
                    .map(|flags| flags & 0x03)
                    .filter(|flags| *flags != 0),
            ) else {
                return;
            };
            // As the DualSense's report: the flags of the motors and the lightbar, then those
            let mut converted = [0; 48];
            converted[..5].copy_from_slice(&[
                2,
                flags & 0x01,
                (flags & 0x02) << 1,
                report[4],
                report[5],
            ]);
            converted[45..48].copy_from_slice(&report[6..9]);
            self.output.apply(&converted)
        };
        let Some(change) = change else { return };
        if change.sets_rumble {
            self.raise_rumble([self.output.low, self.output.high]);
        }
        let output = &self.output;
        let raise = |message| self.queue.raise(self.controller, &message);
        if change.triggers != 0 {
            raise(Message::TriggerEffects {
                flags: change.triggers,
                left: output.left.unwrap_or_default(),
                right: output.right.unwrap_or_default(),
            });
        }
        if let Some(color) = output.color.filter(|_| change.color) {
            raise(Message::Led(color));
        }
    }

    /// struct vibeshine_ds5_event: its type, the size and up to 512 bytes of data
    fn receive_gadget(&mut self, event: &[u8]) {
        const OUTPUT: u32 = 1;
        const PCM: u32 = 2;
        let Some((header, data)) = event.split_at_checked(8) else {
            return;
        };
        let [kind, size] = [0, 4].map(|at| {
            u32::from_ne_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]])
        });
        let Some(data) = data.get(..size as usize) else {
            return;
        };
        match kind {
            OUTPUT => self.apply_output(data, true),
            PCM => self.play_samples(data),
            _ => {}
        }
    }

    /// 48 kHz S16LE samples of the speaker's two channels and the two actuators
    fn play_samples(&mut self, samples: &[u8]) {
        let (frames, rest) = samples.as_chunks::<8>();
        if frames.is_empty() || !rest.is_empty() {
            return;
        }
        if let Some(packetizer) = &mut self.haptics {
            let actuators: Vec<_> = frames.iter().flat_map(|f| f[4..].to_vec()).collect();
            for samples in packetizer.push(&actuators) {
                let message = Message::HapticsPcm {
                    sequence: self.haptics_sequence,
                    samples,
                };
                self.haptics_sequence = self.haptics_sequence.wrapping_add(1);
                // Never displaces trigger, LED or rumble messages
                self.queue
                    .send(self.controller, &message, Admission::Append, false, None);
            }
            return;
        }
        let rumble = [4, 6].map(|at| {
            let sum: f64 = frames
                .iter()
                .map(|f| (f64::from(i16::from_le_bytes([f[at], f[at + 1]])) / 32768.0).powi(2))
                .sum();
            let rms = (sum / frames.len() as f64).sqrt();
            ((rms * 4.0).min(1.0) * 65535.0) as u16
        });
        // Silence must not stop the rumble of output reports
        if rumble != self.pcm_rumble && self.raise_rumble(rumble) {
            self.pcm_rumble = rumble;
        }
    }
}
