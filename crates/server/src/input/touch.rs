//! A client's virtual touchscreen, which the compositor maps to the streamed output

use std::collections::VecDeque;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use std::{env, io, mem};

use log::{info, warn};

use super::uinput::TouchDevice;
use super::{
    Contact, TOUCH_CANCEL, TOUCH_CANCEL_ALL, TOUCH_DOWN, TOUCH_HOVER, TOUCH_MOVE, TOUCH_UP,
};
use crate::spawn::reset_signal_mask;

const TOUCH_HOVER_LEAVE: u8 = 0x06;

#[derive(Default)]
struct Pending {
    contacts: VecDeque<(String, Contact)>,
    /// All contacts are to be lifted first
    cancelled: bool,
    stopping: bool,
}

type Shared = (Mutex<Pending>, Condvar);

/// Mapping can wait for the compositor to discover the device, so contacts go through a thread
pub struct Touchscreen {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Touchscreen {
    pub fn create() -> io::Result<Touchscreen> {
        let mut device = TouchDevice::create()?;
        let shared = Arc::<Shared>::default();
        let thread = {
            let shared = shared.clone();
            thread::Builder::new().spawn(move || run(&shared, &mut device))?
        };
        Ok(Touchscreen {
            shared,
            thread: Some(thread),
        })
    }

    pub fn submit(&self, output: &str, contact: &Contact) {
        let (pending, wake) = &*self.shared;
        let mut pending = pending.lock().unwrap();
        if contact.event_type == TOUCH_CANCEL_ALL || pending.contacts.len() == 4096 {
            pending.contacts.clear();
            pending.cancelled = true;
        }
        if contact.event_type != TOUCH_CANCEL_ALL {
            pending.contacts.push_back((output.to_owned(), *contact));
        }
        wake.notify_one();
    }
}

impl Drop for Touchscreen {
    fn drop(&mut self) {
        self.shared.0.lock().unwrap().stopping = true;
        self.shared.1.notify_one();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run((pending, wake): &Shared, device: &mut TouchDevice) {
    let mut mapping = Mapping::default();
    loop {
        let (output, contact) = {
            let mut pending = wake
                .wait_while(pending.lock().unwrap(), |pending| {
                    !pending.stopping && !pending.cancelled && pending.contacts.is_empty()
                })
                .unwrap();
            if mem::take(&mut pending.cancelled) || pending.stopping {
                device.release_all();
                mapping = Mapping::default();
            }
            if pending.stopping {
                return;
            }
            let Some(next) = pending.contacts.pop_front() else {
                continue;
            };
            next
        };
        mapping.refresh(&output, device, |child| wait(child, pending, wake));
        {
            let pending = pending.lock().unwrap();
            if pending.stopping || pending.cancelled {
                continue;
            }
        }
        match contact.event_type {
            TOUCH_HOVER | TOUCH_DOWN | TOUCH_MOVE => device.place(&contact),
            TOUCH_UP | TOUCH_CANCEL | TOUCH_HOVER_LEAVE => device.release(contact.pointer_id),
            _ => {}
        }
    }
}

/// The exit code of a mapping helper, which is killed once it takes too long or is not needed.
/// That closes its connection to the session broker, which cancels the helper there.
fn wait(
    child: &mut Child,
    pending: &Mutex<Pending>,
    wake: &Condvar,
) -> Result<Option<i32>, Cancelled> {
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut pending = pending.lock().unwrap();
    while !pending.stopping && !pending.cancelled && Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status.code()),
            Ok(None) => {}
            Err(_) => break,
        }
        pending = wake
            .wait_timeout(pending, Duration::from_millis(10))
            .unwrap()
            .0;
    }
    let is_cancelled = pending.stopping || pending.cancelled;
    drop(pending);
    let _ = child.kill();
    let _ = child.wait();
    if is_cancelled {
        Err(Cancelled)
    } else {
        Ok(None)
    }
}

struct Cancelled;

#[derive(Default)]
struct Mapping {
    requested: String,
    checked: Option<Instant>,
    mapped: String,
}

impl Mapping {
    fn refresh(
        &mut self,
        output: &str,
        device: &mut TouchDevice,
        wait: impl FnOnce(&mut Child) -> Result<Option<i32>, Cancelled>,
    ) {
        // The machine host has no compositor credentials. Its broker enters the
        // authoritative Wayland session before running the mapping helper.
        let is_machine_host = env::var_os("VIBESHINE_MACHINE_HOST").is_some();
        if output.is_empty() || !is_machine_host && env::var_os("WAYLAND_DISPLAY").is_none() {
            self.requested.clear();
            self.checked = None;
            return;
        }
        let is_changed = self.requested != output;
        // Recheck even successful assignments: KWin or an output can be recreated
        // while the client retains its uinput device.
        if !is_changed
            && self
                .checked
                .is_some_and(|checked| checked.elapsed() < Duration::from_secs(5))
        {
            return;
        }
        self.requested = output.to_owned();
        self.checked = Some(Instant::now());
        if is_changed {
            device.release_all();
        }
        let Some(node) = device.get_node() else {
            return;
        };
        let mut command = if is_machine_host {
            let mut command = Command::new("/usr/libexec/vibeshine/vibeshine-session-exec");
            command.arg("touch-map");
            command
        } else {
            Command::new("/usr/libexec/vibeshine/vibeshine-touch-map")
        };
        reset_signal_mask(&mut command);
        let result = command
            .args([&node, output])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_or(Ok(None), |mut child| wait(&mut child));
        match result {
            Ok(Some(0)) => {
                if self.mapped != output {
                    info!("Mapped native touch device {node} to {output}");
                }
                self.mapped = output.to_owned();
            }
            Ok(Some(3)) | Err(Cancelled) => {}
            _ => warn!("Unable to associate native touch device {node} with {output}"),
        }
    }
}
