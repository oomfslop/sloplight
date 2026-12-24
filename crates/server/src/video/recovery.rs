//! Confirms that a recovered output is captured again

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::displays;

pub struct Observation {
    device_id: String,
    /// Only a capture opened after this one counts
    generation: u64,
    is_confirmed: AtomicBool,
    /// The capture whose output was another one, and when to look again: its name can be given to
    /// the observed one while it runs
    retry: Mutex<Option<(u64, Instant)>>,
}

impl Observation {
    pub fn is_confirmed(&self) -> bool {
        self.is_confirmed.load(Ordering::Acquire)
    }
}

static GENERATION: AtomicU64 = AtomicU64::new(1);
static OBSERVATIONS: Mutex<Vec<Weak<Observation>>> = Mutex::new(Vec::new());
/// Whether there are any, to check without the lock for each frame
static IS_OBSERVED: AtomicBool = AtomicBool::new(false);

pub fn begin_capture() -> u64 {
    GENERATION.fetch_add(1, Ordering::Relaxed)
}

/// Waits for a frame of the output, from a capture opened after this, until dropped
pub fn watch(device_id: &str) -> Arc<Observation> {
    let mut observations = OBSERVATIONS.lock();
    let observation = Arc::new(Observation {
        device_id: device_id.into(),
        generation: begin_capture(),
        is_confirmed: AtomicBool::new(false),
        retry: Mutex::default(),
    });
    observations.push(Arc::downgrade(&observation));
    IS_OBSERVED.store(true, Ordering::Release);
    observation
}

/// The name of an output can go to another device, so its device has to be looked up
pub fn observe_frame(output: &str, capture: u64) {
    if !IS_OBSERVED.load(Ordering::Acquire) {
        return;
    }
    let now = Instant::now();
    let mut waiting: Vec<_> = {
        let mut observations = OBSERVATIONS.lock();
        observations.retain(|observation| {
            observation
                .upgrade()
                .is_some_and(|observation| !observation.is_confirmed())
        });
        IS_OBSERVED.store(!observations.is_empty(), Ordering::Release);
        observations.iter().filter_map(Weak::upgrade).collect()
    };
    waiting.retain(|observation| {
        capture > observation.generation
            && observation
                .retry
                .lock()
                .is_none_or(|(tried, after)| tried != capture || now >= after)
    });
    if waiting.is_empty() {
        return;
    }
    let devices = displays::enumerate_devices(false);
    let mut ids = devices
        .iter()
        .filter(|device| device.display_name.eq_ignore_ascii_case(output))
        .map(|device| device.device_id.as_str());
    let id = ids.next().filter(|id| {
        !id.is_empty() && !output.is_empty() && ids.all(|other| other.eq_ignore_ascii_case(id))
    });
    for observation in waiting {
        if id.is_some_and(|id| id.eq_ignore_ascii_case(&observation.device_id)) {
            observation.is_confirmed.store(true, Ordering::Release);
        } else {
            *observation.retry.lock() = Some((capture, now + Duration::from_millis(500)));
        }
    }
}
