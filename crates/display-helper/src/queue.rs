use std::collections::VecDeque;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use crate::model::Message;

#[derive(Default)]
pub struct MessageQueue {
    messages: Mutex<VecDeque<Message>>,
    pushed: Condvar,
}

impl MessageQueue {
    pub fn push(&self, message: Message) {
        self.messages.lock().unwrap().push_back(message);
        self.pushed.notify_one();
    }

    pub fn wait_pop(&self, timeout: Duration) -> Option<Message> {
        let messages = self.messages.lock().unwrap();
        let mut messages = self
            .pushed
            .wait_timeout_while(messages, timeout, |m| m.is_empty())
            .unwrap()
            .0;
        messages.pop_front()
    }

    pub fn extract_prefix_while(&self, predicate: impl Fn(&Message) -> bool) -> Vec<Message> {
        let mut messages = self.messages.lock().unwrap();
        let count = messages.iter().take_while(|m| predicate(m)).count();
        messages.drain(..count).collect()
    }

    pub fn remove_if(&self, predicate: impl Fn(&Message) -> bool) -> usize {
        let mut messages = self.messages.lock().unwrap();
        let before = messages.len();
        messages.retain(|m| !predicate(m));
        before - messages.len()
    }
}
