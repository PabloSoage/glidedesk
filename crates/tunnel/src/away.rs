//! What has to be given back before the program ends: devices taken from this computer's
//! drivers, folders that are mounted.

use std::sync::{Condvar, Mutex};
use std::time::Duration;

static AWAY: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

/// Counts as one until dropped: the last thing to be, after what it counts for.
pub(crate) struct Guard(());

impl Guard {
    pub fn new() -> Self {
        *AWAY.0.lock().unwrap() += 1;
        Self(())
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        *AWAY.0.lock().unwrap() -= 1;
        AWAY.1.notify_all();
    }
}

/// To be called before the program ends, once the session is over: it takes a moment.
pub fn wait_until_back() {
    let away = AWAY.0.lock().unwrap();
    let _ = AWAY.1.wait_timeout_while(away, Duration::from_secs(3), |n| *n > 0);
}
