//! Per-client API rate limiting.
//!
//! The public API path bypasses Cloudflare Access so browser `fetch` and the
//! CLI can use the bearer token directly. The token is the only API gate, so
//! the process also enforces a token bucket per client IP. Buckets are
//! in-process (one backend replica); the limits are deliberately generous
//! enough for the SPA's SSE + polling fallback but stop brute force and
//! accidental request loops.
//!
//! Client identity comes from Cloudflare's `CF-Connecting-IP`, then the first
//! `X-Forwarded-For` hop, then `X-Real-IP`. The origin is only reachable
//! through the Coolify/Cloudflare proxy, so those headers cannot be supplied
//! by an arbitrary internet client.

use axum::http::HeaderMap;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub use crate::config::{DEFAULT_RATE_LIMIT_BURST, DEFAULT_RATE_LIMIT_PER_MINUTE};

/// Buckets idle longer than this are dropped when the map is large.
const IDLE_BUCKET_TTL: Duration = Duration::from_secs(15 * 60);
/// Start pruning only after this many distinct clients in one interval.
const PRUNE_THRESHOLD: usize = 8_192;

#[derive(Debug, Clone)]
struct Bucket {
    tokens: f64,
    updated: Instant,
}

/// Token bucket keyed by client identity.
#[derive(Debug)]
pub struct RateLimiter {
    per_minute: f64,
    burst: f64,
    buckets: Mutex<HashMap<String, Bucket>>,
}

impl RateLimiter {
    pub fn new(per_minute: u32, burst: u32) -> Self {
        let per_minute = per_minute.max(1) as f64;
        let burst = burst.max(1) as f64;
        Self {
            per_minute,
            burst,
            buckets: Mutex::new(HashMap::new()),
        }
    }

    pub fn per_minute(&self) -> u32 {
        self.per_minute as u32
    }

    pub fn burst(&self) -> u32 {
        self.burst as u32
    }

    /// Consume one token. Returns `None` when allowed, or the whole seconds
    /// the caller should wait before the next token is available.
    pub fn check(&self, key: &str) -> Option<u64> {
        let now = Instant::now();
        let mut buckets = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        if buckets.len() >= PRUNE_THRESHOLD {
            buckets.retain(|_, bucket| now.duration_since(bucket.updated) <= IDLE_BUCKET_TTL);
        }

        let bucket = buckets.entry(key.to_string()).or_insert(Bucket {
            tokens: self.burst,
            updated: now,
        });
        let elapsed = now.duration_since(bucket.updated).as_secs_f64();
        if elapsed > 0.0 {
            bucket.tokens = (bucket.tokens + elapsed * self.per_minute / 60.0).min(self.burst);
            bucket.updated = now;
        }

        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            None
        } else {
            let needed = 1.0 - bucket.tokens;
            let retry = (needed * 60.0 / self.per_minute).ceil().max(1.0) as u64;
            Some(retry)
        }
    }
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::new(DEFAULT_RATE_LIMIT_PER_MINUTE, DEFAULT_RATE_LIMIT_BURST)
    }
}

/// Extract a stable, non-empty client identity without trusting arbitrary
/// client-supplied forwarding headers beyond the edge proxy.
pub fn client_key(headers: &HeaderMap) -> String {
    for name in ["cf-connecting-ip", "x-real-ip"] {
        if let Some(value) = headers.get(name).and_then(|v| v.to_str().ok()) {
            let value = value.trim();
            if !value.is_empty() {
                return value.chars().take(64).collect();
            }
        }
    }
    if let Some(value) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
        if let Some(first) = value.split(',').next() {
            let first = first.trim();
            if !first.is_empty() {
                return first.chars().take(64).collect();
            }
        }
    }
    "unknown".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn burst_is_consumed_then_retry_is_reported() {
        let limiter = RateLimiter::new(60, 2);
        assert_eq!(limiter.check("a"), None);
        assert_eq!(limiter.check("a"), None);
        assert!(limiter.check("a").is_some());
        assert_eq!(limiter.check("b"), None, "buckets are per client");
    }

    #[test]
    fn refill_eventually_allows_a_request() {
        let limiter = RateLimiter::new(60 * 1000, 1);
        assert_eq!(limiter.check("a"), None);
        assert!(limiter.check("a").is_some());
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(limiter.check("a"), None);
    }

    #[test]
    fn client_key_prefers_cf_header_and_trims_forwarded_chain() {
        let mut headers = HeaderMap::new();
        headers.insert("cf-connecting-ip", HeaderValue::from_static("203.0.113.5"));
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("198.51.100.7, 10.0.0.1"),
        );
        assert_eq!(client_key(&headers), "203.0.113.5");

        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("198.51.100.7, 10.0.0.1"),
        );
        assert_eq!(client_key(&headers), "198.51.100.7");

        assert_eq!(client_key(&HeaderMap::new()), "unknown");
    }
}
