//! When frames start. SteamVR here has no display: its vsync is a timer, and the timer
//! follows the real headset. The client says how long each picture waited for its compositor
//! to take it; the timer moves until that wait is short, which also keeps the two
//! computers' clocks from drifting apart.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Shortest wait aimed at, on a link with no jitter.
const LEAST_WAIT_US: f32 = 1500.0;
/// Most that one report moves the timer.
const MAX_STEP_US: f32 = 100.0;

/// Finds how much to move the frames, from the waits the client reports.
#[derive(Debug, Default)]
pub struct Phase {
    mean: Option<f32>,
    /// Mean distance of the waits from their mean.
    jitter: f32,
}

impl Phase {
    /// One wait; returns by how many microseconds to delay the next frame (negative:
    /// advance it).
    pub fn report(&mut self, wait_us: f32, period_us: f32) -> f32 {
        // A wait close to a whole period is a picture that came just too late for the
        // frame before: a negative wait. The point where one becomes the other is as far as
        // possible from where the wait should be.
        let target = self.target(period_us);
        let mut error = wait_us - target;
        error -= (error / period_us).round() * period_us;
        let wait = target + error;
        let mean = *self.mean.get_or_insert(wait);
        self.mean = Some(mean + (wait - mean) * 0.1);
        self.jitter += ((wait - mean).abs() - self.jitter) * 0.02;
        (error * 0.03).clamp(-MAX_STEP_US, MAX_STEP_US)
    }

    /// The wait to aim at: enough that jitter seldom makes a picture late.
    fn target(&self, period_us: f32) -> f32 {
        (LEAST_WAIT_US + 3.0 * self.jitter).min(period_us * 0.45)
    }
}

pub struct Vsync {
    period_us: AtomicU32,
    /// Moves waiting to be applied, in nanoseconds.
    shift: Mutex<f64>,
    phase: Mutex<Phase>,
    count: Mutex<u64>,
    tick: Condvar,
    stop: AtomicBool,
}

impl Vsync {
    /// Starts the timer; `on_tick` runs at every vsync.
    pub fn start(hz: f32, on_tick: impl Fn() + Send + 'static) -> Arc<Self> {
        let this = Arc::new(Self {
            period_us: AtomicU32::new((1e6 / hz) as u32),
            shift: Mutex::new(0.0),
            phase: Mutex::default(),
            count: Mutex::new(0),
            tick: Condvar::new(),
            stop: AtomicBool::new(false),
        });
        let v = Arc::clone(&this);
        std::thread::Builder::new()
            .name("vr-vsync".into())
            .spawn(move || {
                crate::raise_thread_priority();
                let mut next = Instant::now();
                while !v.stop.load(Ordering::Relaxed) {
                    let period = f64::from(v.period_us.load(Ordering::Relaxed)) * 1000.0;
                    let shift = std::mem::take(&mut *v.shift.lock().unwrap());
                    next += Duration::from_nanos((period + shift).max(period * 0.5) as u64);
                    let now = Instant::now();
                    if next < now {
                        next = now; // the computer was asleep or very busy
                    }
                    sleep_until(next);
                    on_tick();
                    *v.count.lock().unwrap() += 1;
                    v.tick.notify_all();
                }
            })
            .expect("starting a thread");
        this
    }

    pub fn set_rate(&self, hz: f32) {
        self.period_us
            .store((1e6 / hz.clamp(20.0, 500.0)) as u32, Ordering::Relaxed);
        *self.phase.lock().unwrap() = Phase::default();
    }

    /// Until the next vsync.
    pub fn wait(&self) {
        let count = self.count.lock().unwrap();
        let from = *count;
        let _ = self
            .tick
            .wait_timeout_while(count, Duration::from_millis(100), |c| *c == from);
    }

    pub fn feedback(&self, wait_us: u32) {
        let period = self.period_us.load(Ordering::Relaxed) as f32;
        let move_us = self.phase.lock().unwrap().report(wait_us as f32, period);
        *self.shift.lock().unwrap() += f64::from(move_us) * 1000.0;
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Sleeps close to `t` and spins the rest: the system's timers are a fraction of a
/// millisecond off.
pub fn sleep_until(t: Instant) {
    const SPIN: Duration = Duration::from_micros(700);
    if let Some(d) = t
        .checked_duration_since(Instant::now())
        .and_then(|d| d.checked_sub(SPIN))
    {
        std::thread::sleep(d);
    }
    while Instant::now() < t {
        std::hint::spin_loop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Frames that start `offset` into the headset's period and take `delay` to arrive.
    fn settle(period: f32, delay: f32, mut offset: f32, drift: f32) -> f32 {
        let mut p = Phase::default();
        let mut wait = 0.0;
        for i in 0..3000 {
            let noise = ((i * 7919) % 100) as f32 / 100.0 * 400.0 - 200.0;
            let arrival = offset + delay + noise;
            wait = period - arrival.rem_euclid(period);
            offset += p.report(wait, period) + drift;
        }
        wait
    }

    #[test]
    fn frames_settle_just_before_they_are_needed() {
        for period in [1e6 / 144.0, 1e6 / 90.0] {
            for start in [0.0, 0.3, 0.6, 0.95] {
                // A clock 50 ppm off, too.
                let wait = settle(period, 23_000.0, start * period, period * 50e-6);
                assert!((1000.0..3000.0).contains(&wait), "{period} {start}: {wait}");
            }
        }
    }
}
