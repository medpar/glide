//! Wakes a thread that waits for news from several places (commands,
//! PipeWire's callbacks) at once.

use std::sync::{Condvar, Mutex};
use std::time::Duration;

#[derive(Default)]
pub struct Notify {
    count: Mutex<u64>,
    cv: Condvar,
}

impl Notify {
    pub fn bump(&self) {
        *self.count.lock().unwrap() += 1;
        self.cv.notify_all();
    }

    /// The news so far; pass it to `wait` to sleep until there is more.
    pub fn seen(&self) -> u64 {
        *self.count.lock().unwrap()
    }

    /// Sleeps until something happened after `seen`, or `timeout` passed.
    pub fn wait(&self, seen: u64, timeout: Duration) {
        let count = self.count.lock().unwrap();
        if *count != seen || timeout.is_zero() {
            return;
        }
        let _ = self.cv.wait_timeout_while(count, timeout, |c| *c == seen);
    }
}
