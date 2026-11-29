//! A per-client sliding-window limit, in memory. Nothing here needs to survive a restart.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub struct Limiter {
    max: usize,
    window: Duration,
    hits: Mutex<HashMap<IpAddr, VecDeque<Instant>>>,
}

impl Limiter {
    pub fn new(max: usize, window: Duration) -> Self {
        Self {
            max,
            window,
            hits: Mutex::new(HashMap::new()),
        }
    }

    /// Records a hit for `ip` and says whether it is within the limit.
    pub fn allow(&self, ip: IpAddr) -> bool {
        self.allow_at(ip, Instant::now())
    }

    fn allow_at(&self, ip: IpAddr, now: Instant) -> bool {
        let mut hits = self.hits.lock().unwrap_or_else(|e| e.into_inner());
        let q = hits.entry(ip).or_default();
        while q
            .front()
            .is_some_and(|t| now.duration_since(*t) >= self.window)
        {
            q.pop_front();
        }
        if q.len() >= self.max {
            return false;
        }
        q.push_back(now);
        true
    }

    /// Drops clients whose every hit has aged out, so the map cannot grow without bound.
    pub fn prune(&self) {
        let now = Instant::now();
        let mut hits = self.hits.lock().unwrap_or_else(|e| e.into_inner());
        hits.retain(|_, q| {
            q.back()
                .is_some_and(|t| now.duration_since(*t) < self.window)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_then_recovers() {
        let l = Limiter::new(5, Duration::from_secs(3600));
        let ip: IpAddr = "203.0.113.7".parse().unwrap();
        let other: IpAddr = "203.0.113.8".parse().unwrap();
        let t0 = Instant::now();
        for _ in 0..5 {
            assert!(l.allow_at(ip, t0));
        }
        assert!(!l.allow_at(ip, t0 + Duration::from_secs(10)));
        assert!(l.allow_at(other, t0));
        assert!(l.allow_at(ip, t0 + Duration::from_secs(3600)));
    }

    #[test]
    fn prune_forgets_quiet_clients() {
        let l = Limiter::new(1, Duration::from_millis(1));
        let ip: IpAddr = "203.0.113.7".parse().unwrap();
        assert!(l.allow(ip));
        std::thread::sleep(Duration::from_millis(5));
        l.prune();
        assert!(l.hits.lock().unwrap().is_empty());
    }
}
