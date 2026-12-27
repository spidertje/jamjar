//! Per-IP abuse defences for an internet-facing hub: failed-auth rate
//! limiting (with escalating blocks), concurrent-connection caps and the
//! plumbing for handshake timeouts at the call sites.
//!
//! Config lives in atomics so tests (and a future admin API) can tighten
//! thresholds while the hub is behind an `Arc`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
struct FailRec {
    count: u32,
    last: Option<Instant>,
    blocked_until: Option<Instant>,
}

pub struct RateGuard {
    fails: Mutex<HashMap<String, FailRec>>,
    conns: Mutex<HashMap<String, u32>>,
    max_fails: AtomicU32,
    window_secs: AtomicU64,
    block_secs: AtomicU64,
    pub max_conns_per_ip: AtomicU32,
}

/// Counts one open connection for its whole lifetime (HTTP request or WS
/// session); decrements on drop, including on early return / panic.
pub struct ConnGuard(Arc<RateGuard>, String);

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.conn_close(&self.1);
    }
}

impl Default for RateGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl RateGuard {
    pub fn new() -> Self {
        Self {
            fails: Mutex::new(HashMap::new()),
            conns: Mutex::new(HashMap::new()),
            max_fails: AtomicU32::new(8),
            window_secs: AtomicU64::new(60),
            block_secs: AtomicU64::new(30),
            max_conns_per_ip: AtomicU32::new(64),
        }
    }

    /// Fast, deterministic thresholds for tests: block after 2 failures.
    #[cfg(test)]
    pub fn set_test(&self) {
        self.max_fails.store(2, Ordering::Relaxed);
        self.window_secs.store(3600, Ordering::Relaxed);
        self.block_secs.store(60, Ordering::Relaxed);
    }

    /// Whole seconds left on an active block, if any.
    pub fn blocked(&self, ip: &str) -> Option<u64> {
        let g = self.fails.lock().unwrap();
        let until = g.get(ip)?.blocked_until?;
        until
            .checked_duration_since(Instant::now())
            .map(|d| d.as_secs() + 1)
    }

    /// Record a failed key/invite attempt; crossing the threshold starts a
    /// block that doubles per extra failure (capped at 16x base).
    pub fn fail(&self, ip: &str) {
        let now = Instant::now();
        let mut g = self.fails.lock().unwrap();
        // keep the table from becoming its own DoS: drop stale records
        if g.len() > 8192 {
            let window = Duration::from_secs(self.window_secs.load(Ordering::Relaxed));
            g.retain(|_, r| {
                r.last.is_some_and(|t| now.duration_since(t) < window)
                    || r.blocked_until.is_some_and(|u| u > now)
            });
        }
        let window = Duration::from_secs(self.window_secs.load(Ordering::Relaxed));
        let e = g.entry(ip.to_string()).or_default();
        if e.last.is_none_or(|t| now.duration_since(t) > window) {
            e.count = 0;
            e.blocked_until = None;
        }
        e.count += 1;
        e.last = Some(now);
        let max = self.max_fails.load(Ordering::Relaxed);
        if e.count >= max {
            let over = (e.count - max).min(4);
            let secs = self.block_secs.load(Ordering::Relaxed) * (1u64 << over);
            e.blocked_until = Some(now + Duration::from_secs(secs));
        }
    }

    /// A successful auth wipes the slate for that IP.
    pub fn ok(&self, ip: &str) {
        self.fails.lock().unwrap().remove(ip);
    }

    /// Try to open one connection for `ip`; None = over the cap (drop the
    /// socket). On success the returned guard holds the slot until dropped.
    pub fn conn_open(self: &Arc<Self>, ip: &str) -> Option<ConnGuard> {
        let mut c = self.conns.lock().unwrap();
        let cap = self.max_conns_per_ip.load(Ordering::Relaxed);
        if c.get(ip).copied().unwrap_or(0) >= cap {
            return None;
        }
        *c.entry(ip.to_string()).or_default() += 1;
        Some(ConnGuard(self.clone(), ip.to_string()))
    }

    fn conn_close(&self, ip: &str) {
        let mut c = self.conns.lock().unwrap();
        if let Some(n) = c.get_mut(ip) {
            *n -= 1;
            if *n == 0 {
                c.remove(ip);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_after_max_fails_and_escalates() {
        let g = RateGuard::new();
        g.set_test(); // max_fails = 2
        assert_eq!(g.blocked("1.1.1.1"), None);
        g.fail("1.1.1.1");
        assert_eq!(g.blocked("1.1.1.1"), None, "one failure stays open");
        g.fail("1.1.1.1");
        assert!(g.blocked("1.1.1.1").unwrap() > 0, "two failures block");
        g.fail("1.1.1.1"); // escalation must not panic, only extend
        assert!(g.blocked("1.1.1.1").unwrap() > 60, "block doubles");
    }

    #[test]
    fn success_clears_and_isolation_between_ips() {
        let g = RateGuard::new();
        g.set_test();
        g.fail("a");
        g.fail("a");
        assert!(g.blocked("a").is_some());
        g.ok("a");
        assert_eq!(g.blocked("a"), None);
        assert_eq!(g.blocked("b"), None, "another ip unaffected");
    }

    #[test]
    fn stale_failures_reset_after_window() {
        let g = RateGuard::new();
        g.set_test();
        g.max_fails.store(2, Ordering::Relaxed);
        // hand-craft a record whose last failure predates any window
        {
            let mut f = g.fails.lock().unwrap();
            f.insert(
                "old".into(),
                FailRec {
                    count: 1,
                    last: Some(Instant::now() - Duration::from_secs(120)),
                    blocked_until: None,
                },
            );
        }
        g.window_secs.store(1, Ordering::Relaxed);
        g.fail("old");
        assert_eq!(g.blocked("old"), None, "window restarts the count");
    }

    #[test]
    fn conn_slots_are_refcounted() {
        let g = Arc::new(RateGuard::new());
        g.max_conns_per_ip.store(2, Ordering::Relaxed);
        let a = g.conn_open("ip").unwrap();
        let b = g.conn_open("ip").unwrap();
        assert!(g.conn_open("ip").is_none(), "third over cap refused");
        drop(a);
        let c = g.conn_open("ip").unwrap();
        assert!(g.conn_open("ip").is_none());
        drop((b, c));
        assert!(g.conn_open("ip").is_some(), "all slots freed");
    }
}
