// SPDX-License-Identifier: GPL-3.0-or-later

//! DualSense controllers with their USB audio function, which games play haptics through

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use log::{debug, error, info};

use super::dualsense::{LEFT_TRIGGER_EFFECT, Output, RIGHT_TRIGGER_EFFECT, Sensors};
use super::feedback::{Admission, HAPTICS_PCM, Message, Queue, SPEAKER_PCM, SpeakerEpoch};
use super::gamepad::{
    self, Arrival, Contacts, MotionKind, PadTouch, Touch, capabilities, get_pad_event,
    normalize_touch, to_milli,
};
use super::usbip_transport::Controller;
use super::{GAMEPADS, GamepadState};

/// 5 ms of 48 kHz S16LE stereo
const PCM_BLOCK: usize = 960;
const PCM_GAP: Duration = Duration::from_millis(50);

/// Collects whole blocks, and drops what is left of one before a gap
#[derive(Default)]
struct Packetizer {
    samples: Vec<u8>,
    last: Option<Instant>,
}

impl Packetizer {
    fn push(&mut self, samples: &[u8]) -> Vec<[u8; PCM_BLOCK]> {
        if !samples.len().is_multiple_of(4) {
            *self = Packetizer::default();
            return Vec::new();
        }
        if self.has_gap() {
            self.samples.clear();
        }
        self.last = Some(Instant::now());
        self.samples.extend_from_slice(samples);
        let (blocks, rest) = self.samples.as_chunks();
        let blocks = blocks.to_vec();
        self.samples = rest.to_vec();
        blocks
    }

    fn has_gap(&self) -> bool {
        self.last.is_some_and(|last| last.elapsed() > PCM_GAP)
    }
}

/// What the client was not told yet
#[derive(Default)]
struct Pending {
    accelerometer: bool,
    gyroscope: bool,
    rumble: bool,
    color: bool,
    triggers: u8,
}

struct State {
    /// A client owns the controller. Otherwise it is kept for the client's return.
    active: bool,
    /// Windows has started all of the controller's functions
    ready: bool,
    controller: Option<Arc<Controller>>,
    client_controller: u16,
    waveform_capable: bool,
    speaker_capable: bool,
    persist: bool,
    speaker_owner: u64,
    queue: Option<Queue>,
    input: GamepadState,
    sensors: Sensors,
    contacts: Contacts,
    output: Output,
    pending: Pending,
    haptics: Packetizer,
    speaker: Packetizer,
    speaker_epoch: SpeakerEpoch,
    speaker_generation: u32,
    speaker_sequence: u32,
    speaker_position: u64,
    has_received_haptics: bool,
    /// Said once per client
    logged: HashSet<&'static str>,
}

pub struct Slot {
    id: usize,
    /// Held while the controller is attached or removed, which waits for Windows and the
    /// transport's thread. Taken before `state`.
    lifecycle: Mutex<()>,
    state: Mutex<State>,
    /// Changes with the owner of the speaker, unlike the generation. 0 once it ran out.
    speaker_incarnation: AtomicU64,
}

static SLOTS: Mutex<[Option<Arc<Slot>>; GAMEPADS]> = Mutex::new([const { None }; GAMEPADS]);
static IS_APPLICATION_ACTIVE: AtomicBool = AtomicBool::new(false);

fn find(id: usize) -> Option<Arc<Slot>> {
    SLOTS.lock().unwrap()[id].clone()
}

/// Kept controllers go with the application
pub fn set_application_active(active: bool) {
    IS_APPLICATION_ACTIVE.store(active, Ordering::Release);
    if active {
        return;
    }
    let slots: Vec<_> = SLOTS.lock().unwrap().iter().flatten().cloned().collect();
    for slot in slots {
        // Not waiting for one that is being attached
        if !slot.lock().ready {
            continue;
        }
        let _lifecycle = slot.lifecycle.lock().unwrap();
        let mut state = slot.lock();
        if state.active {
            continue;
        }
        state.ready = false;
        let controller = state.controller.take();
        drop(state);
        drop(controller);
    }
}

pub fn create_gamepad(id: usize, arrival: &Arrival, open_queue: &dyn Fn() -> Queue) -> bool {
    if let Some(slot) = find(id) {
        if slot.lock().active {
            return false;
        }
        if slot.resume(arrival, open_queue) {
            info!("Composite DualSense {id} rebound to resumed client");
            return true;
        }
        remove_gamepad(id, false);
    }
    let slot = Arc::new(Slot {
        id,
        lifecycle: Mutex::new(()),
        state: Mutex::new(State {
            active: true,
            ready: false,
            controller: None,
            client_controller: arrival.controller,
            waveform_capable: false,
            speaker_capable: false,
            persist: false,
            speaker_owner: 0,
            queue: Some(open_queue()),
            input: GamepadState::default(),
            sensors: Sensors::default(),
            contacts: Contacts::default(),
            output: Output::default(),
            pending: Pending::default(),
            haptics: Packetizer::default(),
            speaker: Packetizer::default(),
            speaker_epoch: SpeakerEpoch::new(),
            speaker_generation: 0,
            speaker_sequence: 0,
            speaker_position: 0,
            has_received_haptics: false,
            logged: HashSet::new(),
        }),
        speaker_incarnation: AtomicU64::new(1),
    });
    let _lifecycle = slot.lifecycle.lock().unwrap();
    SLOTS.lock().unwrap()[id] = Some(slot.clone());

    let report = {
        let mut state = slot.lock();
        state.bind(arrival);
        state.encode_input()
    };
    let controller = Controller::attach(id as u8, Arc::downgrade(&slot), report).map(Arc::new);
    slot.lock().controller = controller.clone();
    let failure = match controller {
        None => Some(format!(
            "Couldn't attach composite DualSense USB gamepad {id}"
        )),
        Some(controller) => {
            slot.lock().submit();
            (!controller.wait_until_ready(Duration::from_secs(5))).then(|| {
                format!(
                    "Composite DualSense {id} did not enumerate both HID and a four-channel audio endpoint"
                )
            })
        }
    };
    if let Some(failure) = failure {
        error!("{failure}");
        drop(slot.release());
        SLOTS.lock().unwrap()[id] = None;
        return false;
    }

    slot.advance_speaker_incarnation();
    let mut state = slot.lock();
    state.ready = true;
    state.clear_speaker();
    state.clear_haptics();
    state.request_motion(arrival);
    state.flush();
    debug!(
        "Gamepad {id} created as a composite DualSense with USB audio; client waveform haptics {}",
        if state.waveform_capable {
            "supported"
        } else {
            "unsupported"
        }
    );
    true
}

/// Keeps the controller if the client wants that and may still return to the application
pub fn remove_gamepad(id: usize, keep_for_resume: bool) {
    let Some(slot) = find(id) else { return };
    let _lifecycle = slot.lifecycle.lock().unwrap();
    // The controller's callbacks may wait for the state, so it goes without holding that
    let controller = slot.release();
    let mut state = slot.lock();
    if keep_for_resume
        && state.persist
        && state.ready
        && IS_APPLICATION_ACTIVE.load(Ordering::Acquire)
        && controller.as_ref().is_some_and(|c| c.is_connected())
    {
        state.controller = controller;
        info!("Composite DualSense {id} retained while application is paused");
        return;
    }
    state.ready = false;
    drop(state);
    drop(controller);
    SLOTS.lock().unwrap()[id] = None;
}

pub fn update_gamepad(id: usize, input: &GamepadState) {
    if let Some(slot) = find(id) {
        let mut state = slot.lock();
        state.input = *input;
        state.submit();
    }
}

pub fn touch_gamepad(id: usize, touch: &Touch) {
    let (Some(slot), Some(event)) = (find(id), get_pad_event(touch.event_type)) else {
        return;
    };
    let mut state = slot.lock();
    let Some(contact) = state.contacts.assign(touch, event) else {
        return;
    };
    if state.sensors.touch(&PadTouch {
        contact,
        event,
        x: normalize_touch(touch.x),
        y: normalize_touch(touch.y),
        pressure: normalize_touch(touch.pressure),
    }) {
        state.submit();
    }
}

pub fn move_gamepad(id: usize, kind: MotionKind, motion: [f32; 3]) {
    let Some(slot) = find(id) else { return };
    let limit: f32 = match kind {
        MotionKind::Accelerometer => 200.0,
        MotionKind::Gyroscope => 4000.0,
    };
    let mut state = slot.lock();
    state.sensors.set_motion(
        kind,
        motion.map(|value| {
            to_milli(if value.is_finite() {
                value.clamp(-limit, limit)
            } else {
                0.0
            })
        }),
    );
    state.submit();
}

pub fn report_battery(id: usize, battery: u8, percentage: u8) {
    if let Some(slot) = find(id) {
        let mut state = slot.lock();
        state.sensors.set_battery(battery, percentage);
        state.submit();
    }
}

impl Slot {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    pub fn get_speaker_incarnation(&self) -> u64 {
        self.speaker_incarnation.load(Ordering::Acquire)
    }

    fn advance_speaker_incarnation(&self) {
        let next = match self.get_speaker_incarnation() {
            0 => 0,
            current => current.wrapping_add(1),
        };
        self.speaker_incarnation.store(next, Ordering::Release);
    }

    fn resume(&self, arrival: &Arrival, open_queue: &dyn Fn() -> Queue) -> bool {
        let _lifecycle = self.lifecycle.lock().unwrap();
        let mut state = self.lock();
        if !state.ready || !state.controller.as_ref().is_some_and(|c| c.is_connected()) {
            return false;
        }
        self.advance_speaker_incarnation();
        state.client_controller = arrival.controller;
        state.queue = Some(open_queue());
        state.logged.clear();
        state.has_received_haptics = false;
        state.bind(arrival);
        state.clear_speaker();
        state.clear_haptics();
        state.active = true;
        state.request_motion(arrival);
        state.pending.rumble = true;
        state.pending.color = state.output.color.is_some();
        state.pending.triggers = if state.output.left.is_some() || state.output.right.is_some() {
            LEFT_TRIGGER_EFFECT | RIGHT_TRIGGER_EFFECT
        } else {
            0
        };
        state.submit();
        true
    }

    /// Takes the controller from its client with everything released
    fn release(&self) -> Option<Arc<Controller>> {
        self.advance_speaker_incarnation();
        let mut state = self.lock();
        state.active = false;
        state.clear_speaker();
        state.clear_haptics();
        state.queue = None;
        state.input = GamepadState::default();
        state.sensors = Sensors::default();
        state.contacts.clear();
        state.submit();
        state.controller.take()
    }

    /// A report that a game sent to the controller
    pub fn apply_output(&self, report: &[u8]) {
        let mut state = self.lock();
        let Some(change) = state.output.apply(report) else {
            return;
        };
        state.pending.rumble |= change.rumble;
        state.pending.color |= change.color;
        state.pending.triggers |= change.triggers;
        state.flush();
    }

    pub fn raise_haptics(&self, samples: &[u8]) {
        // A later client in the slot can still have packets of the previous one in flight
        static SEQUENCES: [AtomicU32; GAMEPADS] = [const { AtomicU32::new(0) }; GAMEPADS];
        let id = self.id;
        let mut state = self.lock();
        state.flush();
        if !state.has_received_haptics && samples.iter().any(|byte| *byte != 0) {
            state.has_received_haptics = true;
            debug!("Composite DualSense {id} received nonzero USB actuator PCM");
        }
        let controller = state.client_controller;
        let log_blocked = |state: &mut State, reason| {
            if state.logged.insert(reason) {
                debug!(
                    "Composite DualSense {id} PCM not forwarded: {reason}; client-relative controller index={controller}"
                );
            }
        };
        let blocked = if !state.active {
            Some("controller binding inactive")
        } else if !state.ready {
            Some("USB/audio endpoint not ready")
        } else if !state.waveform_capable {
            Some("controller lacks waveform capability")
        } else {
            None
        };
        if let Some(reason) = blocked {
            log_blocked(&mut state, reason);
            state.haptics = Packetizer::default();
            return;
        }
        if !samples.len().is_multiple_of(4) {
            log_blocked(&mut state, "incomplete stereo sample frame");
        }
        if state.haptics.has_gap() {
            state.clear_haptics();
        }
        for samples in state.haptics.push(samples) {
            let message = Message::HapticsPcm {
                sequence: SEQUENCES[id].fetch_add(1, Ordering::Relaxed),
                samples,
            };
            let Some(queue) = &state.queue else { return };
            let send = || queue.send(controller, &message, Admission::Append, false, None);
            // Never waits, and never displaces what other controllers have to say
            let queued = send() || {
                queue.discard(controller, Some(HAPTICS_PCM));
                send()
            };
            let result = if queued {
                "accepted by feedback queue"
            } else {
                "rejected by full or stopped feedback queue"
            };
            if state.logged.insert(result) {
                debug!(
                    "Composite DualSense {id} PCM frame {result}; client-relative controller index={controller}"
                );
            }
        }
    }

    pub fn raise_speaker(&self, samples: &[u8], incarnation: u64) {
        let mut state = self.lock();
        if incarnation == 0
            || incarnation != self.get_speaker_incarnation()
            || !state.active
            || !state.ready
            || !state.speaker_capable
        {
            return;
        }
        let is_whole = samples.len().is_multiple_of(4);
        if !is_whole || state.speaker.has_gap() {
            state.clear_speaker();
        }
        if !is_whole {
            return;
        }
        for samples in state.speaker.push(samples) {
            let message = Message::SpeakerPcm {
                owner: state.speaker_owner,
                generation: state.speaker_generation,
                sequence: state.speaker_sequence,
                position: state.speaker_position,
                samples,
            };
            state.speaker_sequence = state.speaker_sequence.wrapping_add(1);
            state.speaker_position += 240;
            // The client sees a replaced block as a gap in the positions
            if let Some(queue) = &state.queue {
                queue.send(
                    state.client_controller,
                    &message,
                    Admission::ReplaceKind,
                    false,
                    Some(&state.speaker_epoch),
                );
            }
        }
    }
}

impl State {
    fn bind(&mut self, arrival: &Arrival) {
        self.waveform_capable = arrival.capabilities & capabilities::HAPTICS_PCM != 0;
        self.speaker_owner = arrival.speaker_owner;
        self.speaker_capable = arrival.speaker_owner != 0
            && arrival.kind == gamepad::TYPE_PLAYSTATION
            && arrival.capabilities & capabilities::SPEAKER_PCM != 0;
        self.persist = arrival.persist;
    }

    fn request_motion(&mut self, arrival: &Arrival) {
        self.pending.accelerometer = arrival.capabilities & capabilities::ACCELEROMETER != 0;
        self.pending.gyroscope = arrival.capabilities & capabilities::GYROSCOPE != 0;
    }

    fn encode_input(&mut self) -> [u8; 64] {
        self.sensors.encode_input(&self.input)
    }

    fn submit(&mut self) {
        self.flush();
        if self.controller.is_some() {
            let report = self.encode_input();
            if let Some(controller) = &self.controller {
                controller.set_report(report);
            }
        }
    }

    /// Tells the client what changed. What is rejected is tried again with the next change.
    fn flush(&mut self) {
        let Some(queue) = self.queue.as_ref().filter(|_| self.active) else {
            return;
        };
        let publish = |pending: &mut bool, message| {
            if *pending {
                let admission = Admission::ReplaceKind;
                *pending = !queue.send(self.client_controller, &message, admission, false, None);
            }
        };
        let request_motion = |kind| Message::RequestMotion { kind, rate: 100 };
        let pending = &mut self.pending;
        publish(
            &mut pending.accelerometer,
            request_motion(gamepad::MOTION_ACCELEROMETER),
        );
        publish(
            &mut pending.gyroscope,
            request_motion(gamepad::MOTION_GYROSCOPE),
        );
        publish(
            &mut pending.rumble,
            Message::Rumble {
                low: self.output.low,
                high: self.output.high,
            },
        );
        publish(
            &mut pending.color,
            Message::Led(self.output.color.unwrap_or_default()),
        );
        // A program for one trigger must not replace a pending one for the other
        if pending.triggers != 0
            && queue.raise(
                self.client_controller,
                &Message::TriggerEffects {
                    flags: pending.triggers,
                    left: self.output.left.unwrap_or_default(),
                    right: self.output.right.unwrap_or_default(),
                },
            )
        {
            pending.triggers = 0;
        }
    }

    fn clear_haptics(&mut self) {
        self.haptics = Packetizer::default();
        if let Some(queue) = &self.queue {
            queue.discard(self.client_controller, Some(HAPTICS_PCM));
        }
    }

    fn clear_speaker(&mut self) {
        static NEXT_GENERATION: AtomicU32 = AtomicU32::new(1);
        self.speaker = Packetizer::default();
        self.speaker_sequence = 0;
        self.speaker_position = 0;
        // 0 is never current
        self.speaker_generation = match NEXT_GENERATION.fetch_add(1, Ordering::Relaxed) {
            0 => NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
            generation => generation,
        };
        self.speaker_epoch.reset(self.speaker_generation);
        if let Some(queue) = &self.queue {
            queue.discard(self.client_controller, Some(SPEAKER_PCM));
        }
    }
}
