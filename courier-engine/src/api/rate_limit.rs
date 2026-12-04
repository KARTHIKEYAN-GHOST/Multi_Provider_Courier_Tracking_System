//! How often the public API may be called (bug fixes 7b).
//!
//! A token bucket per API key, and one per address for requests whose key is refused: up to
//! a minute's allowance at once, refilled evenly. In memory: the Engine is one process, and a
//! restart only forgets who used how much. Addresses are the connection's own, never a
//! header a client can write (`X-Forwarded-For`): behind a proxy every client is one
//! address, which only requests without a valid key share.

use std::{
    collections::HashMap,
    hash::Hash,
    net::IpAddr,
    sync::Mutex,
    time::{Duration, Instant},
};

use uuid::Uuid;

/// Keys tracked at most; beyond, keys are not limited until room is made. Buckets that are
/// full again are the same as none and are dropped first.
const MAX_TRACKED: usize = 100_000;
/// How often a full table is swept at most: a flood of new keys must not make every
/// request scan it.
const SWEEP_EVERY: Duration = Duration::from_secs(1);

/// `per_minute` requests a minute for each key; 0: no limit.
pub struct Limiter<K> {
    per_minute: u32,
    state: Mutex<Buckets<K>>,
}

struct Buckets<K> {
    buckets: HashMap<K, Bucket>,
    swept: Option<Instant>,
}

struct Bucket {
    tokens: f64,
    at: Instant,
}

impl<K: Eq + Hash + Clone> Limiter<K> {
    pub fn new(per_minute: u32) -> Self {
        Limiter {
            per_minute,
            state: Mutex::new(Buckets {
                buckets: HashMap::new(),
                swept: None,
            }),
        }
    }

    /// Takes one request of `key`'s allowance at `now`; `Err` with how long until the next
    /// one is allowed.
    pub fn take(&self, key: &K, now: Instant) -> Result<(), Duration> {
        if self.per_minute == 0 {
            return Ok(());
        }
        let capacity = f64::from(self.per_minute);
        let rate = capacity / 60.0; // per second
        let refilled = |bucket: &Bucket| {
            (bucket.tokens + now.saturating_duration_since(bucket.at).as_secs_f64() * rate)
                .min(capacity)
        };
        // Nothing here can panic while the lock is held; a poisoned lock is still usable.
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.buckets.len() >= MAX_TRACKED && !state.buckets.contains_key(key) {
            if state
                .swept
                .is_none_or(|swept| now.saturating_duration_since(swept) >= SWEEP_EVERY)
            {
                state
                    .buckets
                    .retain(|_, bucket| refilled(bucket) < capacity);
                state.swept = Some(now);
            }
            if state.buckets.len() >= MAX_TRACKED {
                return Ok(());
            }
        }
        let bucket = state.buckets.entry(key.clone()).or_insert(Bucket {
            tokens: capacity,
            at: now,
        });
        bucket.tokens = refilled(bucket);
        // Requests read the clock before the lock: one may come in slightly out of order.
        bucket.at = bucket.at.max(now);
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            Ok(())
        } else {
            Err(Duration::from_secs_f64((1.0 - bucket.tokens) / rate))
        }
    }

    #[cfg(test)]
    fn tracked(&self) -> usize {
        self.state.lock().unwrap().buckets.len()
    }
}

/// The address a refused request is counted under: an IPv4 address as it is (also one written
/// as IPv6, `::ffff:a.b.c.d`), an IPv6 address by its /64, the block one client is given, so
/// it cannot escape the limit by changing addresses within it.
pub fn counted_address(address: IpAddr) -> IpAddr {
    match address {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => {
                let mut segments = v6.segments();
                segments[4..].fill(0);
                IpAddr::V6(segments.into())
            }
        },
    }
}

/// The API's two limits.
pub struct ApiLimits {
    /// Requests of one API key.
    pub per_key: Limiter<Uuid>,
    /// Requests from one address whose key was missing or refused.
    pub per_refused_address: Limiter<IpAddr>,
}

impl ApiLimits {
    pub fn new(per_key: u32, per_refused_address: u32) -> Self {
        ApiLimits {
            per_key: Limiter::new(per_key),
            per_refused_address: Limiter::new(per_refused_address),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_minutes_allowance_at_once_then_evenly_refilled() {
        let limiter = Limiter::new(60);
        let start = Instant::now();
        for _ in 0..60 {
            assert!(limiter.take(&1, start).is_ok());
        }
        let wait = limiter.take(&1, start).unwrap_err();
        assert!(
            wait > Duration::from_millis(900) && wait <= Duration::from_secs(1),
            "{wait:?}"
        );
        assert!(
            limiter.take(&2, start).is_ok(),
            "another key has its own allowance"
        );
        let later = start + Duration::from_secs(1);
        assert!(limiter.take(&1, later).is_ok(), "one more after a second");
        assert!(limiter.take(&1, later).is_err());
        let much_later = start + Duration::from_secs(3600);
        for _ in 0..60 {
            assert!(
                limiter.take(&1, much_later).is_ok(),
                "never more than a minute's worth"
            );
        }
        assert!(limiter.take(&1, much_later).is_err());
    }

    #[test]
    fn a_request_that_read_the_clock_earlier_gets_no_extra_allowance() {
        let limiter = Limiter::new(60);
        let start = Instant::now();
        let later = start + Duration::from_secs(10);
        for _ in 0..60 {
            assert!(limiter.take(&1, later).is_ok());
        }
        assert!(
            limiter.take(&1, start).is_err(),
            "an earlier reading changes nothing"
        );
        assert!(
            limiter.take(&1, later).is_err(),
            "and the next one is not refilled twice"
        );
    }

    #[test]
    fn ipv6_is_counted_per_64_and_mapped_ipv4_as_ipv4() {
        let count = |text: &str| counted_address(text.parse().unwrap()).to_string();
        assert_eq!(count("2001:db8:1:2:aaaa:bbbb:cccc:dddd"), "2001:db8:1:2::");
        assert_eq!(count("2001:db8:1:2::1"), count("2001:db8:1:2:ffff::9"));
        assert_ne!(count("2001:db8:1:2::1"), count("2001:db8:1:3::1"));
        assert_eq!(count("::ffff:10.0.0.7"), "10.0.0.7");
        assert_eq!(count("10.0.0.7"), "10.0.0.7");
    }

    #[test]
    fn zero_is_no_limit() {
        let limiter = Limiter::new(0);
        let now = Instant::now();
        for _ in 0..1000 {
            assert!(limiter.take(&1, now).is_ok());
        }
        assert_eq!(limiter.tracked(), 0);
    }

    #[test]
    fn a_full_table_forgets_buckets_that_are_full_again_and_never_grows_past_its_size() {
        let limiter = Limiter::new(1);
        let start = Instant::now();
        for key in 0..MAX_TRACKED {
            assert!(limiter.take(&key, start).is_ok());
        }
        // Every bucket is empty: none can be forgotten, so a new key is let through untracked.
        assert!(limiter.take(&MAX_TRACKED, start).is_ok());
        assert_eq!(limiter.tracked(), MAX_TRACKED);
        assert!(
            limiter.take(&0, start).is_err(),
            "a tracked key stays limited"
        );
        // A minute later all are full again: the sweep forgets them and the new key is tracked.
        let later = start + Duration::from_secs(61);
        assert!(limiter.take(&(MAX_TRACKED + 1), later).is_ok());
        assert_eq!(limiter.tracked(), 1);
    }
}
