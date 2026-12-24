//! Which display is captured

use std::cmp::min;
use std::sync::Arc;
use std::thread;
use std::time::Duration;
#[cfg(windows)]
use std::time::Instant;

use log::{error, info, warn};
use parking_lot::Mutex;

use super::backend::{Display, Memory, StreamConfig};
use super::cpp;
use super::request::{Demand, Source};
#[cfg(windows)]
use crate::dhhost;
use crate::settings;
#[cfg(windows)]
use crate::{virtual_display, win};

/// The number of display switches asked for and the last one: an index, or negative to open the
/// display again
static SWITCH: Mutex<(u64, i32)> = Mutex::new((0, 0));

pub fn switch_display(index: i32) {
    let mut switch = SWITCH.lock();
    *switch = (switch.0 + 1, index);
}

#[unsafe(no_mangle)]
extern "C" fn rust_video_switch_display(index: i32) {
    switch_display(index);
}

#[derive(Clone)]
pub struct OpenDisplay {
    pub display: Arc<dyn Display>,
    /// Shown 1:1 from the top left, cut off when it's larger
    pub is_unscaled: bool,
}

pub struct Selector {
    memory: Memory,
    names: Vec<String>,
    index: Option<usize>,
    /// Only this follows the app's virtual display and switches by hand
    follows_process: bool,
    seen_switch: u64,
    /// Names keep their meaning when the list changes, indices don't
    switched_to: Option<String>,
    #[cfg(windows)]
    waiting_since: Option<Instant>,
}

fn find(names: &[String], name: &str) -> Option<usize> {
    names
        .iter()
        .position(|other| other.eq_ignore_ascii_case(name))
}

impl Selector {
    pub fn new(memory: Memory, follows_process: bool) -> Self {
        Self {
            memory,
            names: Vec::new(),
            index: None,
            follows_process,
            seen_switch: SWITCH.lock().0,
            switched_to: None,
            #[cfg(windows)]
            waiting_since: None,
        }
    }

    /// The output captured last
    pub fn get_output(&self) -> Option<&str> {
        Some(self.names.get(self.index?)?)
    }

    /// Whether the display has to be opened again for a switch asked for
    pub fn take_switch(&mut self) -> bool {
        let (count, index) = *SWITCH.lock();
        if count == self.seen_switch {
            return false;
        }
        self.seen_switch = count;
        self.switched_to = None;
        if let Ok(index) = usize::try_from(index)
            && self.follows_process
            && !self.names.is_empty()
        {
            self.switched_to = Some(self.names[min(index, self.names.len() - 1)].clone());
        }
        index < 0 || self.switched_to.is_some()
    }

    /// Finds the output to capture, None while it isn't there
    pub fn select(&mut self, required: Option<&str>, logs_failure: bool) -> Option<String> {
        if let Some(required) = required.filter(|name| !name.is_empty()) {
            self.names = cpp::get_display_names(self.memory);
            self.index = find(&self.names, required);
            if self.index.is_none() {
                // Anything else in the list could be a physical display
                self.names.clear();
            }
        } else {
            self.refresh(logs_failure);
        }
        let last = self.names.len().checked_sub(1);
        self.index = last.map(|last| min(self.index.unwrap_or(0), last));
        #[cfg(windows)]
        if !self.follow_virtual_display() {
            return None;
        }
        self.index?;

        self.take_switch();
        if let Some(index) = self
            .switched_to
            .take()
            .and_then(|name| find(&self.names, &name))
        {
            self.index = Some(index);
        }
        self.get_output().map(str::to_owned)
    }

    /// Lists the displays again and keeps to the same one
    fn refresh(&mut self, logs_failure: bool) {
        let switched = settings::get_output_override();
        let output = cpp::map_output_name(&settings::get_active_output().to_str());
        let current = self.get_output().map(str::to_owned);
        let names = cpp::get_display_names(self.memory);
        if !names.is_empty() {
            self.names = names;
        } else if self.names.is_empty() {
            self.names = vec![output.clone()];
        } else {
            // The names from before a topology change would include displays disabled since
            #[cfg(windows)]
            let is_changing = dhhost::get_ms_since_apply() < 5000 && !output.is_empty();
            #[cfg(not(windows))]
            let is_changing = false;
            if !is_changing {
                if logs_failure {
                    error!("No displays were found after reenumeration; retrying with backoff.");
                }
                return;
            }
            if logs_failure {
                info!(
                    "No displays found after reenumeration during topology change; using configured output [{output}] instead of stale list"
                );
            }
            self.names = vec![output.clone()];
        }

        self.index = Some(0);
        if let Some(switched) = switched
            && !output.is_empty()
        {
            if let Some(index) = find(&self.names, &output) {
                self.index = Some(index);
                return;
            }
            warn!(
                "Runtime display override [{}] mapped to [{output}] but was not found in the capture display list",
                switched.to_str()
            );
        }
        match current.filter(|current| !current.is_empty()) {
            Some(current) => match find(&self.names, &current) {
                Some(index) => self.index = Some(index),
                None => {
                    warn!("Previous active display [{current}] is no longer present");
                    if !output.is_empty() {
                        self.index = find(&self.names, &output).or(Some(0));
                    }
                }
            },
            None => self.index = find(&self.names, &output).or(Some(0)),
        }
    }

    /// Selects the app's virtual display if there has to be one, false while it isn't there: the
    /// first one of the list may be a physical display
    #[cfg(windows)]
    fn follow_virtual_display(&mut self) -> bool {
        if self.names.is_empty() {
            self.waiting_since = None;
            return false;
        }
        if !self.follows_process || !prefers_virtual_display() {
            self.waiting_since = None;
            return true;
        }
        let desired = get_virtual_output();
        if let Some(index) = desired.as_deref().and_then(|name| find(&self.names, name)) {
            self.index = Some(index);
            self.waiting_since = None;
            return true;
        }
        let desired = desired.as_deref().unwrap_or("(unresolved)");
        let output = settings::get_active_output().to_str();
        match self.waiting_since {
            None => {
                self.waiting_since = Some(Instant::now());
                log::debug!(
                    "Capture waiting for virtual display to become ready. desired='{desired}' active_output='{output}' available=[{}]",
                    self.names.join(", ")
                );
            }
            Some(since) if since.elapsed() >= Duration::from_secs(3) => {
                self.waiting_since = None;
                log::debug!(
                    "Capture virtual display wait timed out after 3000ms. desired='{desired}' active_output='{output}'. Retrying without changing the capture target."
                );
            }
            Some(_) => {}
        }
        false
    }

    /// Selects a display and opens it once, None to retry. `keeps_trying` gives a display that
    /// was just captured time to come back.
    pub fn open(
        &mut self,
        demand: &Demand,
        logs_failure: bool,
        keeps_trying: bool,
    ) -> Option<OpenDisplay> {
        let required = match &demand.source {
            Source::Black => {
                let display = cpp::open_synthetic_display(self.memory, &demand.stream, None, true);
                return Some(OpenDisplay {
                    display: display?,
                    is_unscaled: false,
                });
            }
            Source::ExactOutput(output) => output.as_deref(),
            Source::ActiveOutput => None,
        };
        let output = self.select(required, logs_failure)?;
        if logs_failure && !keeps_trying {
            info!(
                "Capture worker selecting source={} output='{output}'.",
                match demand.source {
                    Source::ActiveOutput => 0,
                    Source::ExactOutput(_) => 1,
                    Source::Black => 2,
                }
            );
        }
        let is_unscaled = is_unscaled(&demand.stream);
        let mut attempts = u32::from(keeps_trying) + 1;
        let mut delay = Duration::from_millis(200);
        #[cfg(windows)]
        if keeps_trying && dhhost::get_ms_since_apply() < 5000 {
            attempts = 5;
            delay = Duration::from_millis(300);
        }
        loop {
            let display =
                cpp::open_display(self.memory, &output, &demand.stream, None, is_unscaled);
            if let Some(display) = display {
                return Some(OpenDisplay {
                    display,
                    is_unscaled,
                });
            }
            if keeps_trying {
                thread::sleep(delay);
                delay += Duration::from_millis(100);
            }
            attempts -= 1;
            if attempts == 0 {
                return None;
            }
        }
    }
}

fn is_unscaled(_stream: &StreamConfig) -> bool {
    #[cfg(windows)]
    if !_stream.desk_client.is_empty() {
        return crate::desk::get_options(&_stream.desk_client)
            .is_some_and(|options| options.direct);
    }
    false
}

/// How often a display that isn't there is tried again, and logged
#[derive(Default)]
pub struct Retry(u32);

impl Retry {
    pub fn is_logged(&self) -> bool {
        self.0 == 0 || self.0.is_power_of_two()
    }

    pub fn wait(&mut self) {
        thread::sleep(Duration::from_millis(min(50 << min(self.0, 6), 2000)));
        self.0 = self.0.saturating_add(1);
    }
}

#[cfg(windows)]
fn prefers_virtual_display() -> bool {
    if win::is_lock_screen_active() && virtual_display::has_active_physical_display() {
        return false;
    }
    if let Some(output) = settings::get_output_override() {
        return dhhost::is_virtual_display_output(&output.to_str());
    }
    if !dhhost::is_driver_installed() {
        return false;
    }
    let displays = dhhost::enumerate_virtual_displays();
    if displays.is_empty() {
        return false;
    }
    let output = settings::get_active_output().to_str();
    let video = settings::get().video;
    dhhost::is_virtual_display_output(&output)
        || video.virtual_display_mode != 0
        || video.dd.activate_virtual_display
        || displays.iter().any(|display| display.is_active)
            && !virtual_display::has_active_physical_display()
}

#[cfg(windows)]
fn get_virtual_output() -> Option<String> {
    let map = |name: &str| {
        let name = cpp::map_output_name(name);
        name.get(..11)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(r"\\.\DISPLAY"))
            .then_some(name)
    };
    let displays = dhhost::enumerate_virtual_displays();
    let outputs: Vec<_> = displays
        .iter()
        .filter_map(|display| Some((map(&display.device_name)?, display.is_active)))
        .collect();
    let configured = settings::get_active_output().to_str();
    let configured = dhhost::is_virtual_display_output(&configured)
        .then(|| map(&configured))
        .flatten();
    let is_configured = |(name, _): &&(String, bool)| {
        configured
            .as_ref()
            .is_some_and(|configured| configured.eq_ignore_ascii_case(name))
    };
    outputs
        .iter()
        .find(is_configured)
        .or_else(|| outputs.iter().find(|(_, is_active)| *is_active))
        .or(outputs.first())
        .map(|(name, _)| name.clone())
}
