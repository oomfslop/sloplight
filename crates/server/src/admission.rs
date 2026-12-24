//! Keeps the host end-stream shortcut apart from stream starts and teardowns: it waits for the
//! running ones, refuses new ones meanwhile and drops the starts requested before it

use std::cell::Cell;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(windows)]
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex, MutexGuard};

/// Odd while the shortcut's action holds admission closed
static EPOCH: AtomicU64 = AtomicU64::new(0);
/// The threads inside an activity
static ACTIVE: Mutex<usize> = Mutex::new(0);
static IDLE: Condvar = Condvar::new();
#[cfg(windows)]
static TERMINAL: Mutex<()> = Mutex::new(());
static LIFECYCLE: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy)]
struct Thread {
    depth: u32,
    registered: bool,
    /// Runs the shortcut's action
    terminal: bool,
}

thread_local! {
    static THREAD: Cell<Thread> = const {
        Cell::new(Thread { depth: 0, registered: false, terminal: false })
    };
}

/// Entry never waits: cleanup holding the lifecycle gate has to defer while the shortcut drains.
/// Nested ones belong to the thread's outermost.
pub struct Activity(PhantomData<*const ()>);

impl Drop for Activity {
    fn drop(&mut self) {
        let mut thread = THREAD.get();
        thread.depth -= 1;
        if thread.depth == 0 && thread.registered {
            thread.registered = false;
            *ACTIVE.lock() -= 1;
            IDLE.notify_all();
        }
        THREAD.set(thread);
    }
}

pub fn get_ticket() -> u64 {
    EPOCH.load(Ordering::Acquire)
}

fn is_open(ticket: u64) -> bool {
    ticket & 1 == 0
}

/// None while the shortcut's action runs
pub fn enter() -> Option<Activity> {
    let mut thread = THREAD.get();
    if thread.depth == 0 && !thread.terminal {
        let mut active = ACTIVE.lock();
        if !is_open(get_ticket()) {
            return None;
        }
        *active += 1;
        thread.registered = true;
    }
    thread.depth += 1;
    THREAD.set(thread);
    Some(Activity(PhantomData))
}

/// None once the shortcut dropped the start requested at the ticket
pub fn enter_start(ticket: u64) -> Option<Activity> {
    enter().filter(|_| is_open(ticket) && ticket == get_ticket())
}

/// Runs `action` with nothing else active. False if the activity didn't drain in time or
/// `is_authorized` changed.
#[cfg(windows)]
pub fn terminate(is_authorized: impl Fn() -> bool, action: impl FnOnce()) -> bool {
    let thread = THREAD.get();
    if thread.depth != 0 || thread.terminal {
        return false;
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    let Some(_terminal) = TERMINAL.try_lock_until(deadline) else {
        return false;
    };
    if !is_authorized() {
        return false;
    }

    struct Reopen;
    impl Drop for Reopen {
        fn drop(&mut self) {
            THREAD.set(Thread {
                terminal: false,
                ..THREAD.get()
            });
            let _active = ACTIVE.lock();
            EPOCH.fetch_add(1, Ordering::Release);
        }
    }
    let mut active = ACTIVE.lock();
    EPOCH.fetch_add(1, Ordering::AcqRel);
    let _reopen = Reopen;
    let timed_out = IDLE
        .wait_while_until(&mut active, |active| *active != 0, deadline)
        .timed_out();
    let drained = !timed_out || *active == 0;
    drop(active);
    if !drained || !is_authorized() {
        return false;
    }
    THREAD.set(Thread {
        terminal: true,
        ..THREAD.get()
    });
    action();
    true
}

/// The gate that stream starts, resumes and the end of teardowns take in turns
pub struct Lifecycle(#[allow(dead_code)] MutexGuard<'static, ()>);

impl Lifecycle {
    pub fn lock() -> Lifecycle {
        Lifecycle(LIFECYCLE.lock())
    }

    pub fn try_lock() -> Option<Lifecycle> {
        LIFECYCLE.try_lock().map(Lifecycle)
    }

    /// # Safety
    /// The calling side entered it with a Lifecycle it forgot
    #[cfg(windows)]
    pub unsafe fn unlock_forgotten() {
        unsafe { LIFECYCLE.force_unlock() };
    }
}
