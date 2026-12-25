#![cfg(target_os = "linux")]

mod common;

use std::process::Command;
use std::sync::{Arc, Mutex};

use common::{Bus, Compositor};

#[derive(Clone)]
struct Device {
    vendor: u32,
    ignores_changes: bool,
    output: String,
    changes: u32,
}

struct InputDevice(Arc<Mutex<Device>>);

#[zbus::interface(name = "org.kde.KWin.InputDevice")]
impl InputDevice {
    #[zbus(property, name = "vendor")]
    fn get_vendor(&self) -> u32 {
        self.0.lock().unwrap().vendor
    }

    #[zbus(property, name = "product")]
    fn get_product(&self) -> u32 {
        0xDEAD
    }

    #[zbus(property, name = "touch")]
    fn is_touch(&self) -> bool {
        true
    }

    #[zbus(property, name = "name")]
    fn get_name(&self) -> &str {
        "Touch passthrough"
    }

    #[zbus(property, name = "sysName")]
    fn get_node(&self) -> &str {
        "event27"
    }

    #[zbus(property, name = "outputName")]
    fn output_name(&self) -> String {
        self.0.lock().unwrap().output.clone()
    }

    #[zbus(property, name = "outputName")]
    fn set_output_name(&mut self, output: String) {
        let mut device = self.0.lock().unwrap();
        device.changes += 1;
        if !device.ignores_changes {
            device.output = output;
        }
    }
}

#[test]
fn only_the_virtual_device_is_mapped_to_an_output_that_exists() {
    let bus = Bus::start();
    let compositor = Compositor::start();
    let map = |node: &str, output: &str| {
        Command::new(env!("CARGO_BIN_EXE_vibeshine-touch-map"))
            .args([node, output])
            .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
            .env("WAYLAND_DISPLAY", compositor.get_socket())
            .status()
            .unwrap()
            .code()
    };
    assert_eq!(map("event27", "HDMI-A-1"), Some(3), "without KWin");

    let device = Arc::new(Mutex::new(Device {
        vendor: 0xBEEF,
        ignores_changes: false,
        output: "DP-1".to_owned(),
        changes: 0,
    }));
    let kwin = bus.connect();
    kwin.object_server()
        .at(
            "/org/kde/KWin/InputDevice/event27",
            InputDevice(device.clone()),
        )
        .unwrap();
    kwin.request_name("org.kde.KWin").unwrap();
    let get_state = || {
        let device = device.lock().unwrap();
        (device.output.clone(), device.changes)
    };

    for _ in 0..2 {
        assert_eq!(map("event27", "HDMI-A-1"), Some(0));
        assert_eq!(get_state(), ("HDMI-A-1".to_owned(), 1));
    }
    assert_eq!(map("event27", "DP-9"), Some(1), "an output that is gone");
    assert_eq!(map("../event27", "HDMI-A-1"), Some(126));
    device.lock().unwrap().output.clear();
    device.lock().unwrap().vendor = 1;
    assert_eq!(map("event27", "HDMI-A-1"), Some(126), "a physical device");
    assert_eq!(get_state(), (String::new(), 1));
    device.lock().unwrap().vendor = 0xBEEF;
    device.lock().unwrap().ignores_changes = true;
    assert_eq!(map("event27", "HDMI-A-1"), Some(1), "not applied");
}
