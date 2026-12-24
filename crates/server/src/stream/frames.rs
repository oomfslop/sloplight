//! The captures' frames waiting to be sent

use std::collections::VecDeque;
use std::time::Instant;

use parking_lot::{Condvar, Mutex};

use crate::video::Packet;

pub struct QueuedFrame {
    /// The session it's for
    pub channel: usize,
    pub packet: Packet,
    pub enqueued: Instant,
}

#[derive(Default)]
struct State {
    queue: VecDeque<QueuedFrame>,
    is_stopped: bool,
}

#[derive(Default)]
pub struct Frames {
    state: Mutex<State>,
    changed: Condvar,
}

impl Frames {
    /// `replaces_pending` puts it in place of the channel's frame that wasn't sent yet
    pub fn push(&self, channel: usize, packet: Packet, replaces_pending: bool) {
        let frame = QueuedFrame {
            channel,
            packet,
            enqueued: Instant::now(),
        };
        let mut state = self.state.lock();
        if state.is_stopped {
            return;
        }
        let pending = state
            .queue
            .iter_mut()
            .find(|pending| replaces_pending && pending.channel == channel);
        if let Some(pending) = pending {
            *pending = frame;
            return;
        }
        if state.queue.len() == 32 {
            if replaces_pending {
                return;
            }
            // Sending hangs behind
            state.queue.clear();
        }
        state.queue.push_back(frame);
        self.changed.notify_one();
    }

    /// None once stopped
    pub fn pop(&self) -> Option<QueuedFrame> {
        let mut state = self.state.lock();
        self.changed
            .wait_while(&mut state, |state| state.queue.is_empty() && !state.is_stopped);
        if state.is_stopped {
            return None;
        }
        state.queue.pop_front()
    }

    pub fn stop(&self) {
        let mut state = self.state.lock();
        state.is_stopped = true;
        state.queue.clear();
        self.changed.notify_all();
    }
}
