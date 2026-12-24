//! Touch, pen and touchpad contacts on synthetic pointer devices

use std::f32::consts::FRAC_PI_4;
use std::f64::consts::PI;
use std::mem;
use std::sync::LazyLock;
use std::time::Duration;

use log::{error, info, warn};
use windows::Win32::Foundation::{POINT, RECT};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::UI::Controls::{
    HSYNTHETICPOINTERDEVICE, POINTER_FEEDBACK_DEFAULT, POINTER_FEEDBACK_MODE,
    POINTER_FEEDBACK_NONE, POINTER_TYPE_INFO, POINTER_TYPE_INFO_0,
};
use windows::Win32::UI::Input::Pointer::{
    POINTER_FLAG_CANCELED, POINTER_FLAG_CONFIDENCE, POINTER_FLAG_DOWN, POINTER_FLAG_INCONTACT,
    POINTER_FLAG_INRANGE, POINTER_FLAG_NONE, POINTER_FLAG_UP, POINTER_FLAG_UPDATE, POINTER_INFO,
    POINTER_PEN_INFO, POINTER_TOUCH_INFO,
};
use windows::Win32::UI::WindowsAndMessaging::{
    PEN_FLAG_BARREL, PEN_FLAG_ERASER, PEN_MASK_NONE, PEN_MASK_PRESSURE, PEN_MASK_ROTATION,
    PEN_MASK_TILT_X, PEN_MASK_TILT_Y, POINTER_INPUT_TYPE, PT_PEN, PT_TOUCH, TOUCH_MASK_CONTACTAREA,
    TOUCH_MASK_NONE, TOUCH_MASK_ORIENTATION, TOUCH_MASK_PRESSURE,
};
use windows::core::{BOOL, Error, PCSTR, s, w};

use super::injector::with_injector;
use super::{
    Contact, ROTATION_UNKNOWN, TOUCH_CANCEL, TOUCH_CANCEL_ALL, TOUCH_DOWN, TOUCH_HOVER, TOUCH_MOVE,
    TOUCH_UP, Trackpad, TrackpadContact, Viewport, schedule,
};
use crate::win_capture::sync_thread_desktop;

const BUTTON_ONLY: u8 = 5;
const HOVER_LEAVE: u8 = 6;
const PT_TOUCHPAD: POINTER_INPUT_TYPE = POINTER_INPUT_TYPE(5);
const TOUCH_CONTACTS: usize = 10;

/// SYNTHETIC_DEVICE_CREATION_PARAMS of Windows 11
#[repr(C)]
struct DeviceParameters {
    kind: POINTER_INPUT_TYPE,
    max_count: u32,
    feedback: POINTER_FEEDBACK_MODE,
    monitor: HMONITOR,
    /// In 0.01 mm
    width: u32,
    height: u32,
    options: u32,
}

struct Api {
    create: unsafe extern "system" fn(
        POINTER_INPUT_TYPE,
        u32,
        POINTER_FEEDBACK_MODE,
    ) -> HSYNTHETICPOINTERDEVICE,
    inject:
        unsafe extern "system" fn(HSYNTHETICPOINTERDEVICE, *const POINTER_TYPE_INFO, u32) -> BOOL,
    destroy: unsafe extern "system" fn(HSYNTHETICPOINTERDEVICE),
    /// Windows 11 builds that take touchpads have it
    create_with:
        Option<unsafe extern "system" fn(*const DeviceParameters) -> HSYNTHETICPOINTERDEVICE>,
}

static API: LazyLock<Option<Api>> = LazyLock::new(|| unsafe {
    let user32 = GetModuleHandleW(w!("user32.dll")).ok()?;
    let find = |name: PCSTR| GetProcAddress(user32, name);
    Some(Api {
        create: mem::transmute(find(s!("CreateSyntheticPointerDevice"))?),
        inject: mem::transmute(find(s!("InjectSyntheticPointerInput"))?),
        destroy: mem::transmute(find(s!("DestroySyntheticPointerDevice"))?),
        create_with: mem::transmute(find(s!("CreateSyntheticPointerDevice2"))),
    })
});

pub fn supports_touch() -> bool {
    API.is_some()
}

pub fn supports_trackpad() -> bool {
    API.as_ref().is_some_and(|api| api.create_with.is_some())
}

struct Device {
    api: &'static Api,
    handle: HSYNTHETICPOINTERDEVICE,
}

impl Device {
    fn new(
        api: &'static Api,
        create: impl FnOnce() -> HSYNTHETICPOINTERDEVICE,
    ) -> Result<Device, u32> {
        let handle = create();
        if handle.is_invalid() {
            return Err(get_last_error());
        }
        Ok(Device { api, handle })
    }

    fn inject(&self, contacts: &[POINTER_TYPE_INFO]) -> Result<(), u32> {
        let inject = || {
            unsafe { (self.api.inject)(self.handle, contacts.as_ptr(), contacts.len() as u32) }
                .as_bool()
        };
        if inject() || (sync_thread_desktop() && inject()) {
            Ok(())
        } else {
            Err(get_last_error())
        }
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        unsafe { (self.api.destroy)(self.handle) };
    }
}

fn get_last_error() -> u32 {
    super::device::get_error_code(&Error::from_thread())
}

struct Touch {
    device: Device,
    /// In the order that Windows got them. A lifted one stays until the next event.
    contacts: Vec<POINTER_TOUCH_INFO>,
}

impl Touch {
    fn inject(&self) -> Result<(), u32> {
        let contacts: Vec<_> = self
            .contacts
            .iter()
            .map(|contact| POINTER_TYPE_INFO {
                r#type: PT_TOUCH,
                Anonymous: POINTER_TYPE_INFO_0 {
                    touchInfo: *contact,
                },
            })
            .collect();
        self.device.inject(&contacts)
    }

    fn cancel(&mut self) {
        self.contacts.retain(is_active);
        for contact in &mut self.contacts {
            update_pointer(&mut contact.pointerInfo, TOUCH_CANCEL_ALL, POINT::default());
            contact.touchMask = TOUCH_MASK_NONE;
        }
        if !self.contacts.is_empty()
            && let Err(e) = self.inject()
        {
            warn!("Failed to cancel all virtual touch input: {e}");
        }
        self.contacts.clear();
    }

    /// The index of the pointer's contact, a new one if necessary. None if there is no more room.
    fn find_contact(&mut self, pointer_id: u32, event_type: u8) -> Option<usize> {
        self.contacts.retain(is_active);
        let found = self
            .contacts
            .iter()
            .position(|contact| contact.pointerInfo.pointerId == pointer_id);
        if let Some(index) = found {
            let flags = self.contacts[index].pointerInfo.pointerFlags;
            if event_type == TOUCH_DOWN && flags & POINTER_FLAG_INCONTACT != POINTER_FLAG_NONE {
                warn!("Pointer {pointer_id} already down. Did the client drop an up/cancel event?");
            }
            return Some(index);
        }
        if !matches!(event_type, TOUCH_HOVER | TOUCH_DOWN) {
            warn!(
                "Unexpected new pointer {pointer_id} for event {event_type}. Did the client drop a down/hover event?"
            );
        }
        if self.contacts.len() == TOUCH_CONTACTS {
            return None;
        }
        self.contacts.push(POINTER_TOUCH_INFO {
            pointerInfo: POINTER_INFO {
                pointerType: PT_TOUCH,
                pointerId: pointer_id,
                ..Default::default()
            },
            ..Default::default()
        });
        Some(self.contacts.len() - 1)
    }
}

fn is_active(contact: &POINTER_TOUCH_INFO) -> bool {
    contact.pointerInfo.pointerFlags != POINTER_FLAG_NONE
}

struct Pen {
    device: Device,
    info: POINTER_PEN_INFO,
}

impl Pen {
    fn inject(&self) -> Result<(), u32> {
        self.device.inject(&[POINTER_TYPE_INFO {
            r#type: PT_PEN,
            Anonymous: POINTER_TYPE_INFO_0 { penInfo: self.info },
        }])
    }
}

/// Pans and zooms, the pointer stays the mouse's
struct Touchpad {
    device: Device,
    width: u32,
    height: u32,
    /// The pointers of the contacts that are down, with their places in 0.01 mm
    slots: [Option<(u32, POINT)>; 5],
    /// From the client's milliseconds to ours, set as each gesture starts
    clock_offset: u32,
    last_time: u32,
}

/// A client's devices, which go with it
#[derive(Default)]
pub struct PointerDevices {
    touch: Option<Touch>,
    pen: Option<Pen>,
    touchpad: Option<Touchpad>,
    /// Outdates the scheduled refreshes
    touch_generation: u64,
    pen_generation: u64,
}

// Any thread can use the devices, and the pointers in the contacts are null
unsafe impl Send for PointerDevices {}

/// Windows cancels interactions that aren't updated within about a second
fn schedule_refresh(context: usize, pen: bool, generation: u64) {
    schedule(Duration::from_millis(50), move || {
        with_injector(|injector| {
            if let Some(devices) = injector.pointers.get_mut(&context)
                && devices.refresh(pen, generation)
            {
                schedule_refresh(context, pen, generation);
            }
        });
    });
}

fn update_pointer(pointer: &mut POINTER_INFO, event_type: u8, position: POINT) {
    let flags = &mut pointer.pointerFlags;
    let in_contact = POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT;
    match event_type {
        TOUCH_HOVER => {
            *flags &= !POINTER_FLAG_INCONTACT;
            *flags |= POINTER_FLAG_INRANGE | POINTER_FLAG_UPDATE;
            pointer.ptPixelLocation = position;
        }
        TOUCH_DOWN => {
            *flags |= in_contact | POINTER_FLAG_DOWN;
            pointer.ptPixelLocation = position;
        }
        TOUCH_MOVE => {
            *flags |= in_contact | POINTER_FLAG_UPDATE;
            pointer.ptPixelLocation = position;
        }
        // The client sends a hover if the pointer remains in range
        TOUCH_UP => {
            *flags &= !in_contact;
            *flags |= POINTER_FLAG_UP;
        }
        TOUCH_CANCEL | TOUCH_CANCEL_ALL => {
            *flags |= if *flags & POINTER_FLAG_INCONTACT == POINTER_FLAG_NONE {
                POINTER_FLAG_UPDATE
            } else {
                POINTER_FLAG_UP
            };
            *flags &= !in_contact;
            *flags |= POINTER_FLAG_CANCELED;
        }
        HOVER_LEAVE => {
            *flags &= !in_contact;
            *flags |= POINTER_FLAG_UPDATE;
        }
        // Windows takes buttons from active pointers only
        BUTTON_ONLY => {
            if *flags != POINTER_FLAG_NONE {
                *flags |= POINTER_FLAG_UPDATE;
            }
        }
        _ => warn!("Unknown touch event: {event_type}"),
    }
}

/// Clears the flags of a single frame, and tells if the pointer is still there
fn finish_frame(pointer: &mut POINTER_INFO) -> bool {
    pointer.pointerFlags &=
        !(POINTER_FLAG_DOWN | POINTER_FLAG_UP | POINTER_FLAG_CANCELED | POINTER_FLAG_UPDATE);
    pointer.pointerFlags != POINTER_FLAG_NONE
}

fn map_position(viewport: &Viewport, contact: &Contact) -> POINT {
    POINT {
        x: (contact.x * viewport.width as f32 + viewport.offset_x as f32) as i32,
        y: (contact.y * viewport.height as f32 + viewport.offset_y as f32) as i32,
    }
}

/// The contact area around the position, within the viewport
fn map_area(viewport: &Viewport, contact: &Contact, position: POINT) -> RECT {
    // At 45 degrees both axes count equally
    let major_angle = if contact.rotation == ROTATION_UNKNOWN {
        FRAC_PI_4
    } else {
        (f64::from(contact.rotation) * (PI / 180.0)) as f32
    };
    let minor_angle = (f64::from(major_angle) + PI / 2.0) as f32;
    let (major, minor) = (contact.contact_area_major, contact.contact_area_minor);
    let width = major_angle.cos() * major + minor_angle.cos() * minor;
    let height = major_angle.sin() * major + minor_angle.sin() * minor;
    let before = |at: i32, size: f32| (at as f32 - (size / 2.0).floor()) as i32;
    let after = |at: i32, size: f32| (at as f32 + (size / 2.0).ceil()) as i32;
    RECT {
        left: before(position.x, width).max(viewport.offset_x),
        right: after(position.x, width).min(viewport.offset_x + viewport.width),
        top: before(position.y, height).max(viewport.offset_y),
        bottom: after(position.y, height).min(viewport.offset_y + viewport.height),
    }
}

impl PointerDevices {
    fn refresh(&mut self, pen: bool, generation: u64) -> bool {
        let current = if pen {
            self.pen_generation
        } else {
            self.touch_generation
        };
        if generation != current {
            return false;
        }
        let (name, result) = if pen {
            ("pen", self.pen.as_ref().map(Pen::inject))
        } else {
            ("touch", self.touch.as_ref().map(Touch::inject))
        };
        if let Some(Err(e)) = result {
            warn!("Failed to refresh virtual {name} input: {e}");
        }
        true
    }

    pub fn touch(&mut self, context: usize, viewport: &Viewport, contact: &Contact) {
        let Some(api) = &*API else {
            warn!("Touch input requires Windows 10 1809 or later");
            return;
        };
        if self.touch.is_none() {
            if contact.event_type == TOUCH_CANCEL_ALL {
                return;
            }
            info!("Creating virtual touch input device");
            match Device::new(api, || unsafe {
                (api.create)(PT_TOUCH, TOUCH_CONTACTS as u32, POINTER_FEEDBACK_DEFAULT)
            }) {
                Ok(device) => {
                    self.touch = Some(Touch {
                        device,
                        contacts: Vec::new(),
                    });
                }
                Err(e) => warn!("Failed to create virtual touch device: {e}"),
            }
        }
        let Some(touch) = &mut self.touch else { return };
        self.touch_generation += 1;
        if contact.event_type == TOUCH_CANCEL_ALL {
            touch.cancel();
            return;
        }

        let (pointer_id, event_type) = (contact.pointer_id, contact.event_type);
        let index = touch.find_contact(pointer_id, event_type).or_else(|| {
            error!("No unused pointer entries! Cancelling all active touches!");
            touch.cancel();
            touch.find_contact(pointer_id, event_type)
        });
        let Some(index) = index else { return };
        let info = &mut touch.contacts[index];
        let position = map_position(viewport, contact);
        update_pointer(&mut info.pointerInfo, event_type, position);
        info.touchMask = TOUCH_MASK_NONE;
        if info.pointerInfo.pointerFlags & POINTER_FLAG_INCONTACT == POINTER_FLAG_NONE {
            info.pressure = 0;
            info.rcContact = RECT::default();
        } else {
            if contact.pressure == 0.0 {
                info.pressure = 512;
            } else {
                info.touchMask |= TOUCH_MASK_PRESSURE;
                info.pressure = (contact.pressure * 1024.0) as u32;
            }
            if contact.contact_area_major != 0.0 && contact.contact_area_minor != 0.0 {
                info.touchMask |= TOUCH_MASK_CONTACTAREA;
                info.rcContact = map_area(viewport, contact, info.pointerInfo.ptPixelLocation);
            }
        }
        if contact.rotation == ROTATION_UNKNOWN {
            info.orientation = 0;
        } else {
            info.touchMask |= TOUCH_MASK_ORIENTATION;
            info.orientation = contact.rotation.into();
        }

        if let Err(e) = touch.inject() {
            warn!("Failed to inject virtual touch input: {e}");
            return;
        }
        if finish_frame(&mut touch.contacts[index].pointerInfo) || touch.contacts.len() > 1 {
            schedule_refresh(context, false, self.touch_generation);
        }
    }

    pub fn pen(&mut self, context: usize, viewport: &Viewport, contact: &Contact) {
        const TOOL_UNKNOWN: u8 = 0;
        const TOOL_ERASER: u8 = 2;
        const TILT_UNKNOWN: u8 = 0xFF;
        let Some(api) = &*API else {
            warn!("Pen input requires Windows 10 1809 or later");
            return;
        };
        if self.pen.is_none() {
            if contact.event_type == TOUCH_CANCEL_ALL {
                return;
            }
            info!("Creating virtual pen input device");
            match Device::new(api, || unsafe {
                (api.create)(PT_PEN, 1, POINTER_FEEDBACK_DEFAULT)
            }) {
                Ok(device) => {
                    self.pen = Some(Pen {
                        device,
                        info: POINTER_PEN_INFO {
                            pointerInfo: POINTER_INFO {
                                pointerType: PT_PEN,
                                ..Default::default()
                            },
                            ..Default::default()
                        },
                    });
                }
                Err(e) => warn!("Failed to create virtual pen device: {e}"),
            }
        }
        let Some(pen) = &mut self.pen else { return };
        self.pen_generation += 1;

        let info = &mut pen.info;
        let position = map_position(viewport, contact);
        update_pointer(&mut info.pointerInfo, contact.event_type, position);
        // Windows knows a single button
        if contact.pen_buttons == 0 {
            info.penFlags &= !PEN_FLAG_BARREL;
        } else {
            info.penFlags |= PEN_FLAG_BARREL;
        }
        match contact.tool_type {
            TOOL_UNKNOWN => {}
            TOOL_ERASER => info.penFlags |= PEN_FLAG_ERASER,
            _ => info.penFlags &= !PEN_FLAG_ERASER,
        }
        info.penMask = PEN_MASK_NONE;
        info.pressure = 0;
        info.rotation = 0;
        info.tiltX = 0;
        info.tiltY = 0;
        if info.pointerInfo.pointerFlags & POINTER_FLAG_INCONTACT != POINTER_FLAG_NONE
            && contact.pressure != 0.0
        {
            info.penMask |= PEN_MASK_PRESSURE;
            info.pressure = (contact.pressure * 1024.0) as u32;
        }
        if contact.rotation != ROTATION_UNKNOWN {
            info.penMask |= PEN_MASK_ROTATION;
            info.rotation = contact.rotation.into();
            if contact.tilt != TILT_UNKNOWN {
                let rotation = f64::from(contact.rotation).to_radians();
                let (radius, z) = f64::from(contact.tilt).to_radians().sin_cos();
                info.penMask |= PEN_MASK_TILT_X | PEN_MASK_TILT_Y;
                info.tiltX = (((-rotation).sin() * radius).atan2(z) * 180.0 / PI) as i32;
                info.tiltY = (((-rotation).cos() * radius).atan2(z) * 180.0 / PI) as i32;
            }
        }

        if let Err(e) = pen.inject() {
            warn!("Failed to inject virtual pen input: {e}");
            return;
        }
        if finish_frame(&mut pen.info.pointerInfo) {
            schedule_refresh(context, true, self.pen_generation);
        }
    }

    pub fn trackpad(&mut self, trackpad: &Trackpad) {
        let Some(api) = &*API else { return };
        let Some(create) = api.create_with else {
            return;
        };
        let to_size = |millimeters: f32| (millimeters * 100.0).round() as u32;
        let (width, height) = (to_size(trackpad.width), to_size(trackpad.height));
        let contacts = &trackpad.contacts[..usize::from(trackpad.count).min(5)];
        // Another size takes a new device, between gestures
        self.touchpad.take_if(|touchpad| {
            touchpad.slots.iter().all(Option::is_none)
                && (touchpad.width, touchpad.height) != (width, height)
        });
        if self.touchpad.is_none() {
            const PHYSICAL_SIZE: u32 = 0x1;
            const GESTURE_ONLY: u32 = 0x2;
            if contacts.is_empty() || width == 0 || height == 0 {
                return;
            }
            let parameters = DeviceParameters {
                kind: PT_TOUCHPAD,
                max_count: 5,
                feedback: POINTER_FEEDBACK_NONE,
                monitor: HMONITOR::default(),
                width,
                height,
                options: PHYSICAL_SIZE | GESTURE_ONLY,
            };
            match Device::new(api, || unsafe { create(&parameters) }) {
                Ok(device) => {
                    info!(
                        "Created a virtual precision touchpad of {} x {} mm",
                        trackpad.width, trackpad.height
                    );
                    self.touchpad = Some(Touchpad {
                        device,
                        width,
                        height,
                        slots: [None; 5],
                        clock_offset: 0,
                        last_time: 0,
                    });
                }
                Err(e) => warn!("Failed to create a virtual precision touchpad: {e}"),
            }
        }
        if let Some(touchpad) = &mut self.touchpad {
            touchpad.update(contacts, trackpad.timestamp);
        }
    }
}

impl Touchpad {
    fn update(&mut self, contacts: &[TrackpadContact], timestamp: u32) {
        // The same finger keeps its slot
        let mut slots: [Option<(u32, POINT)>; 5] = [None; 5];
        for contact in contacts {
            let slot = self
                .slots
                .iter()
                .position(|slot| slot.is_some_and(|(id, _)| id == contact.id))
                .or_else(|| (0..5).find(|i| self.slots[*i].is_none() && slots[*i].is_none()));
            if let Some(slot) = slot {
                let scale = |value: f32, size: u32| (value * size as f32).round() as i32;
                let position = POINT {
                    x: scale(contact.x, self.width),
                    y: scale(contact.y, self.height),
                };
                slots[slot] = Some((contact.id, position));
            }
        }

        // Timed by when the fingers were there on the client: the network delivers frames in
        // bursts, and Windows takes a flick's speed and the inertia after it from these times
        let in_gesture = self.slots.iter().any(Option::is_some);
        let mut time = unsafe { GetTickCount() };
        if timestamp != 0 {
            if !in_gesture {
                self.clock_offset = time.wrapping_sub(timestamp);
            }
            time = timestamp.wrapping_add(self.clock_offset);
        }
        if in_gesture && time.wrapping_sub(self.last_time) as i32 <= 0 {
            time = self.last_time.wrapping_add(1);
        }
        self.last_time = time;

        // The fingers that are down, and those lifting at their last place
        let frame: Vec<_> = slots
            .iter()
            .zip(&self.slots)
            .enumerate()
            .filter_map(|(i, (now, before))| {
                let (_, position) = now.or(*before)?;
                // Windows derives down, update and up from these
                let contact = now.map_or(POINTER_FLAG_NONE, |_| {
                    POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT
                });
                Some(POINTER_TYPE_INFO {
                    r#type: PT_TOUCHPAD,
                    Anonymous: POINTER_TYPE_INFO_0 {
                        touchInfo: POINTER_TOUCH_INFO {
                            pointerInfo: POINTER_INFO {
                                pointerType: PT_TOUCHPAD,
                                pointerId: i as u32,
                                pointerFlags: contact | POINTER_FLAG_CONFIDENCE,
                                ptHimetricLocation: position,
                                dwTime: time,
                                ..Default::default()
                            },
                            ..Default::default()
                        },
                    },
                })
            })
            .collect();
        if frame.is_empty() {
            return;
        }
        if let Err(e) = self.device.inject(&frame) {
            warn!("Failed to inject virtual touchpad input: {e}");
        }
        self.slots = slots;
    }
}
