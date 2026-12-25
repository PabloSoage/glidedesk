//! What someone who has not logged in may do: a growing wait for addresses that keep failing
//! ([`RateLimiter`]), and few connections at a time ([`Gate`]) for a short time
//! ([`LOGIN_TIME`]). Every front end uses them.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// From connecting to having sent the password.
pub const LOGIN_TIME: Duration = Duration::from_secs(15);

/// Connections not logged in yet: at most this many in all, and from one address.
const MAX_PENDING: usize = 256;
const MAX_PENDING_PER_IP: usize = 16;

/// Counts the connections that have not logged in, so that they cannot use up memory, file
/// descriptors or CPU time on handshakes.
#[derive(Default)]
pub struct Gate(Mutex<HashMap<IpAddr, usize>>);

/// One of those connections; it stops counting when dropped.
pub struct Pending {
    gate: Arc<Gate>,
    ip: IpAddr,
}

impl Gate {
    pub fn new() -> Arc<Self> {
        Arc::default()
    }

    /// `None`: too many already, close it.
    pub fn enter(self: &Arc<Self>, ip: IpAddr) -> Option<Pending> {
        let ip = key(ip);
        let mut map = self.0.lock().unwrap();
        if map.values().sum::<usize>() >= MAX_PENDING {
            return None;
        }
        let n = map.entry(ip).or_default();
        if *n >= MAX_PENDING_PER_IP {
            return None;
        }
        *n += 1;
        Some(Pending {
            gate: Arc::clone(self),
            ip,
        })
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        let mut map = self.gate.0.lock().unwrap();
        if let Some(n) = map.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                map.remove(&self.ip);
            }
        }
    }
}

/// Failures allowed before the first wait.
const FREE_FAILURES: u32 = 2;
/// The wait doubles from 1 s with each failure, up to this.
const MAX_WAIT: Duration = Duration::from_secs(60);
/// Failures older than this are forgotten.
const FORGET: Duration = Duration::from_secs(15 * 60);
/// Addresses remembered at most; beyond it the oldest go.
const MAX_ENTRIES: usize = 4096;

struct Attempt {
    failures: u32,
    locked_until: Option<Instant>,
    last: Instant,
}

/// Failed logins per client address. IPv6 clients count per /64, the block one host
/// usually has.
#[derive(Default)]
pub struct RateLimiter {
    attempts: Mutex<HashMap<IpAddr, Attempt>>,
}

fn key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => {
                let s = v6.segments();
                IpAddr::V6(std::net::Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
            }
        },
        v4 => v4,
    }
}

/// The wait after `failures` failures.
fn wait_after(failures: u32) -> Option<Duration> {
    let n = failures.checked_sub(FREE_FAILURES + 1)?;
    Some(Duration::from_secs(1u64 << n.min(6)).min(MAX_WAIT))
}

impl RateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    /// How long `ip` must still wait before trying again, if it must.
    pub fn check(&self, ip: IpAddr) -> Option<Duration> {
        let now = Instant::now();
        let map = self.attempts.lock().unwrap();
        let until = map.get(&key(ip))?.locked_until?;
        (now < until).then(|| until - now)
    }

    /// To be called before checking a password, with [`Self::record_success`] after it if it
    /// was right: the attempt counts as failed meanwhile, so many at once do not get more
    /// guesses than one after another. The error is how long to wait.
    pub fn attempt(&self, ip: IpAddr) -> Result<(), Duration> {
        let now = Instant::now();
        let mut map = self.attempts.lock().unwrap();
        if let Some(until) = map.get(&key(ip)).and_then(|a| a.locked_until)
            && now < until
        {
            return Err(until - now);
        }
        Self::count_failure(&mut map, ip, now);
        Ok(())
    }

    /// Records a failed login; returns the wait it imposes, if any.
    pub fn record_failure(&self, ip: IpAddr) -> Option<Duration> {
        Self::count_failure(&mut self.attempts.lock().unwrap(), ip, Instant::now())
    }

    fn count_failure(
        map: &mut HashMap<IpAddr, Attempt>,
        ip: IpAddr,
        now: Instant,
    ) -> Option<Duration> {
        if map.len() >= MAX_ENTRIES {
            map.retain(|_, a| now.duration_since(a.last) < FORGET);
            if map.len() >= MAX_ENTRIES
                && let Some(oldest) = map.iter().min_by_key(|(_, a)| a.last).map(|(k, _)| *k)
            {
                map.remove(&oldest);
            }
        }
        let a = map.entry(key(ip)).or_insert(Attempt {
            failures: 0,
            locked_until: None,
            last: now,
        });
        if now.duration_since(a.last) > FORGET {
            a.failures = 0;
        }
        a.failures += 1;
        a.last = now;
        let wait = wait_after(a.failures);
        a.locked_until = wait.map(|w| now + w);
        wait
    }

    /// A successful login clears the address's failures.
    pub fn record_success(&self, ip: IpAddr) {
        self.attempts.lock().unwrap().remove(&key(ip));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_grow_to_a_minute() {
        let waits: Vec<_> = (1..=10)
            .map(|n| wait_after(n).map(|d| d.as_secs()))
            .collect();
        assert_eq!(
            waits,
            [
                None,
                None,
                Some(1),
                Some(2),
                Some(4),
                Some(8),
                Some(16),
                Some(32),
                Some(60),
                Some(60)
            ]
        );
    }

    #[test]
    fn limiter() {
        let limiter = RateLimiter::new();
        let ip: IpAddr = "192.0.2.1".parse().unwrap();
        assert_eq!(limiter.record_failure(ip), None);
        assert_eq!(limiter.record_failure(ip), None);
        assert_eq!(limiter.check(ip), None);
        assert_eq!(limiter.record_failure(ip), Some(Duration::from_secs(1)));
        assert!(limiter.check(ip).is_some());
        // Another address is not affected.
        assert_eq!(limiter.check("192.0.2.2".parse().unwrap()), None);
        limiter.record_success(ip);
        assert_eq!(limiter.check(ip), None);
    }

    #[test]
    fn attempts_at_once_count() {
        let limiter = RateLimiter::new();
        let ip: IpAddr = "192.0.2.1".parse().unwrap();
        // None has been found wrong yet, and still the fourth has to wait.
        let let_in = (0..10).filter(|_| limiter.attempt(ip).is_ok()).count();
        assert_eq!(let_in, 3);
        limiter.record_success(ip);
        assert!(limiter.attempt(ip).is_ok());
    }

    #[test]
    fn gate() {
        let gate = Gate::new();
        let ip = |i: usize| IpAddr::from([192, 0, 2, i as u8]);
        let mut held: Vec<_> = (0..MAX_PENDING_PER_IP)
            .map(|_| gate.enter(ip(0)).unwrap())
            .collect();
        assert!(gate.enter(ip(0)).is_none());
        held.pop();
        held.push(gate.enter(ip(0)).unwrap());
        for i in MAX_PENDING_PER_IP..MAX_PENDING {
            held.push(gate.enter(ip(i / MAX_PENDING_PER_IP)).unwrap());
        }
        assert!(gate.enter(ip(200)).is_none());
        held.clear();
        assert!(gate.0.lock().unwrap().is_empty());
    }

    #[test]
    fn ipv6_counts_per_64() {
        let limiter = RateLimiter::new();
        for i in 1..=3 {
            limiter.record_failure(format!("2001:db8:1:2::{i}").parse().unwrap());
        }
        assert!(limiter.check("2001:db8:1:2::99".parse().unwrap()).is_some());
        assert_eq!(limiter.check("2001:db8:1:3::1".parse().unwrap()), None);
        // An IPv4 client on a dual-stack socket is its IPv4 address.
        limiter.record_failure("::ffff:192.0.2.7".parse().unwrap());
        assert!(
            limiter
                .attempts
                .lock()
                .unwrap()
                .contains_key(&"192.0.2.7".parse().unwrap())
        );
    }
}
