//! A per-client sliding-window limit, in memory. Nothing here needs to survive a restart.
//!
//! IPv6 clients are counted by their /64 (one subscriber usually holds a whole /64, so counting single
//! addresses would give an attacker unlimited fresh buckets). The table has a hard size cap: when it is
//! full the oldest clients are forgotten, so memory use cannot grow without bound.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv6Addr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Most clients remembered at once per limiter.
const MAX_CLIENTS: usize = 20_000;

/// The bucket an address counts in: itself for IPv4, its /64 for IPv6.
pub fn bucket(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => {
            let s = v6.segments();
            IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
        v4 => v4,
    }
}

pub struct Limiter {
    max: usize,
    window: Duration,
    cap: usize,
    hits: Mutex<HashMap<IpAddr, VecDeque<Instant>>>,
}

impl Limiter {
    pub fn new(max: usize, window: Duration) -> Self {
        Self::with_cap(max, window, MAX_CLIENTS)
    }

    pub fn with_cap(max: usize, window: Duration, cap: usize) -> Self {
        Self {
            max,
            window,
            cap: cap.max(1),
            hits: Mutex::new(HashMap::new()),
        }
    }

    /// Records a hit for `ip` and says whether it is within the limit.
    pub fn allow(&self, ip: IpAddr) -> bool {
        self.allow_at(ip, Instant::now())
    }

    fn allow_at(&self, ip: IpAddr, now: Instant) -> bool {
        let key = bucket(ip);
        let mut hits = self.hits.lock().unwrap_or_else(|e| e.into_inner());
        if !hits.contains_key(&key) && hits.len() >= self.cap {
            self.make_room(&mut hits, now);
        }
        let q = hits.entry(key).or_default();
        self.expire(q, now);
        if q.len() >= self.max {
            return false;
        }
        q.push_back(now);
        true
    }

    /// Whether `ip` is under the limit, without counting a hit.
    pub fn has_room(&self, ip: IpAddr) -> bool {
        let now = Instant::now();
        let hits = self.hits.lock().unwrap_or_else(|e| e.into_inner());
        hits.get(&bucket(ip)).is_none_or(|q| {
            q.iter()
                .filter(|t| now.duration_since(**t) < self.window)
                .count()
                < self.max
        })
    }

    /// Counts a hit without checking the limit.
    pub fn record(&self, ip: IpAddr) {
        let now = Instant::now();
        let key = bucket(ip);
        let mut hits = self.hits.lock().unwrap_or_else(|e| e.into_inner());
        if !hits.contains_key(&key) && hits.len() >= self.cap {
            self.make_room(&mut hits, now);
        }
        let q = hits.entry(key).or_default();
        self.expire(q, now);
        q.push_back(now);
    }

    fn expire(&self, q: &mut VecDeque<Instant>, now: Instant) {
        while q
            .front()
            .is_some_and(|t| now.duration_since(*t) >= self.window)
        {
            q.pop_front();
        }
    }

    /// Frees space in a full table: forget finished clients first, then the quietest eighth.
    fn make_room(&self, hits: &mut HashMap<IpAddr, VecDeque<Instant>>, now: Instant) {
        hits.retain(|_, q| {
            q.back()
                .is_some_and(|t| now.duration_since(*t) < self.window)
        });
        if hits.len() < self.cap {
            return;
        }
        let mut by_age: Vec<(Instant, IpAddr)> = hits
            .iter()
            .filter_map(|(k, q)| q.back().map(|t| (*t, *k)))
            .collect();
        by_age.sort_unstable();
        for (_, k) in by_age.into_iter().take((self.cap / 8).max(1)) {
            hits.remove(&k);
        }
    }

    /// Drops clients whose every hit has aged out.
    pub fn prune(&self) {
        let now = Instant::now();
        let mut hits = self.hits.lock().unwrap_or_else(|e| e.into_inner());
        hits.retain(|_, q| {
            q.back()
                .is_some_and(|t| now.duration_since(*t) < self.window)
        });
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.hits.lock().unwrap().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn limits_then_recovers() {
        let l = Limiter::new(5, Duration::from_secs(3600));
        let (a, other) = (ip("203.0.113.7"), ip("203.0.113.8"));
        let t0 = Instant::now();
        for _ in 0..5 {
            assert!(l.allow_at(a, t0));
        }
        assert!(!l.allow_at(a, t0 + Duration::from_secs(10)));
        assert!(l.allow_at(other, t0));
        assert!(l.allow_at(a, t0 + Duration::from_secs(3600)));
    }

    #[test]
    fn prune_forgets_quiet_clients() {
        let l = Limiter::new(1, Duration::from_millis(1));
        assert!(l.allow(ip("203.0.113.7")));
        std::thread::sleep(Duration::from_millis(5));
        l.prune();
        assert_eq!(l.len(), 0);
    }

    #[test]
    fn ipv6_clients_share_one_bucket_per_64() {
        let l = Limiter::new(2, Duration::from_secs(3600));
        assert!(l.allow(ip("2001:db8:1:2::1")));
        assert!(l.allow(ip("2001:db8:1:2:aaaa:bbbb:cccc:dddd")));
        // a fresh address in the same /64 gets no fresh bucket
        assert!(!l.allow(ip("2001:db8:1:2:1234::9")));
        // a different /64 is a different client
        assert!(l.allow(ip("2001:db8:1:3::1")));
        assert_eq!(l.len(), 2);
        // an IPv4-mapped address counts as the IPv4 address
        assert_eq!(bucket(ip("::ffff:203.0.113.9")), ip("203.0.113.9"));
    }

    #[test]
    fn the_table_never_outgrows_its_cap() {
        let l = Limiter::with_cap(1, Duration::from_secs(3600), 16);
        for i in 0..1000u32 {
            let ip = IpAddr::from([10, (i >> 8) as u8, (i & 255) as u8, 1]);
            l.allow(ip);
            assert!(l.len() <= 16, "{} clients after {i}", l.len());
        }
        // the newest client is still remembered
        assert!(!l.allow(IpAddr::from([10, 3, 231, 1])));
    }

    #[test]
    fn has_room_and_record_count_separately_from_allow() {
        let l = Limiter::new(2, Duration::from_secs(3600));
        let k = ip("0.0.0.0");
        assert!(l.has_room(k));
        l.record(k);
        assert!(l.has_room(k));
        l.record(k);
        assert!(!l.has_room(k));
    }
}
