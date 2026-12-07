//! Per-caller request limits for the hosted server: one customer, agent or
//! runaway script can't use up an instance's handlers and database pool.
//!
//! - **Who is a caller.** The credential sent (the API key or the session
//!   cookie, hashed, never kept), else the client address that the proxy
//!   forwards. It is checked before sign-in, so it costs no database query.
//! - **The limit.** A token bucket per caller: `LLM_WIKI_RATE_PER_SECOND`
//!   requests a second (default 20) with bursts up to `LLM_WIKI_RATE_BURST`
//!   (default 60). `LLM_WIKI_RATE_PER_SECOND=0` turns it off.
//! - **Not limited:** the ingest and connector workers (they authenticate
//!   with the worker secret and pace themselves), the health check, and the
//!   web app's static files.
//! - **Per instance.** Each instance counts on its own, so behind a load
//!   balancer a caller gets up to N times the limit across N instances. A
//!   shared counter (Redis) can replace the map when that matters.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Limits {
    pub per_second: f64,
    pub burst: f64,
}

impl Limits {
    pub(crate) fn from_env() -> Option<Self> {
        let read = |name: &str, default: f64| std::env::var(name).ok().and_then(|v| v.trim().parse::<f64>().ok()).unwrap_or(default);
        let per_second = read("LLM_WIKI_RATE_PER_SECOND", 20.0);
        if per_second <= 0.0 {
            return None;
        }
        Some(Self { per_second, burst: read("LLM_WIKI_RATE_BURST", 60.0).max(1.0) })
    }
}

#[derive(Debug, Clone, Copy)]
struct Bucket {
    tokens: f64,
    at: Instant,
}

/// Callers not seen for this long are dropped from the map.
const IDLE_SECONDS: f64 = 600.0;
/// The map is swept for idle callers at most this often.
const SWEEP_EVERY: usize = 10_000;

pub(crate) struct Limiter {
    limits: Limits,
    buckets: Mutex<(HashMap<u64, Bucket>, usize)>,
}

impl Limiter {
    pub(crate) fn new(limits: Limits) -> Self {
        Self { limits, buckets: Mutex::new((HashMap::new(), 0)) }
    }

    /// `Ok` to go ahead, or `Err(seconds)` to wait before the next request.
    pub(crate) fn check(&self, caller: u64, now: Instant) -> Result<(), u64> {
        let Ok(mut guard) = self.buckets.lock() else { return Ok(()) };
        let (map, calls) = &mut *guard;
        *calls += 1;
        if *calls % SWEEP_EVERY == 0 {
            map.retain(|_, b| now.saturating_duration_since(b.at).as_secs_f64() < IDLE_SECONDS);
        }
        let Limits { per_second, burst } = self.limits;
        let bucket = map.entry(caller).or_insert(Bucket { tokens: burst, at: now });
        let elapsed = now.saturating_duration_since(bucket.at).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * per_second).min(burst);
        bucket.at = now;
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            Ok(())
        } else {
            Err(((1.0 - bucket.tokens) / per_second).ceil().max(1.0) as u64)
        }
    }
}

/// The process's limiter, or `None` when limits are off.
pub(crate) fn global() -> Option<&'static Limiter> {
    static LIMITER: OnceLock<Option<Limiter>> = OnceLock::new();
    LIMITER.get_or_init(|| Limits::from_env().map(Limiter::new)).as_ref()
}

/// Whether a request is counted at all.
pub(crate) fn applies(path: &str, headers: &[(String, String)]) -> bool {
    let worker = headers.iter().any(|(k, _)| k == "x-llm-wiki-worker");
    !worker && path.starts_with("/api/") && path != "/api/v1/health" && !path.starts_with("/api/v1/worker/")
}

/// Who is asking: a hash of the credential, else of the forwarded client
/// address. Header names must be lowercase.
pub(crate) fn caller(headers: &[(String, String)]) -> u64 {
    let get = |name: &str| headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
    let prefix = format!("{}=", super::auth::SESSION_COOKIE);
    let session = get("cookie").and_then(|c| c.split(';').map(str::trim).find(|p| p.starts_with(&prefix)));
    let who = match (get("authorization"), session) {
        (Some(auth), _) => format!("auth:{auth}"),
        (None, Some(cookie)) => format!("cookie:{cookie}"),
        _ => {
            let ip = get("x-forwarded-for").and_then(|v| v.split(',').next()).or_else(|| get("x-real-ip")).unwrap_or("unknown");
            format!("ip:{}", ip.trim())
        }
    };
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    who.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn buckets_refill_and_callers_are_separate() {
        let limiter = Limiter::new(Limits { per_second: 2.0, burst: 3.0 });
        let t0 = Instant::now();
        for _ in 0..3 {
            assert!(limiter.check(1, t0).is_ok());
        }
        assert_eq!(limiter.check(1, t0), Err(1), "the burst is spent");
        assert!(limiter.check(2, t0).is_ok(), "another caller has its own bucket");
        assert!(limiter.check(1, t0 + Duration::from_millis(500)).is_ok(), "half a second refills one request");
        assert!(limiter.check(1, t0 + Duration::from_millis(500)).is_err());
    }

    #[test]
    fn callers_and_exemptions() {
        let h = |pairs: &[(&str, &str)]| pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<Vec<_>>();
        let a = caller(&h(&[("authorization", "Bearer lwk_a")]));
        let b = caller(&h(&[("authorization", "Bearer lwk_b")]));
        assert_ne!(a, b);
        assert_eq!(a, caller(&h(&[("authorization", "Bearer lwk_a"), ("x-forwarded-for", "1.2.3.4")])));
        assert_ne!(caller(&h(&[("x-forwarded-for", "1.2.3.4, 10.0.0.1")])), caller(&h(&[("x-forwarded-for", "5.6.7.8")])));
        assert!(applies("/api/v1/agent/projects/p/memories/search", &[]));
        assert!(!applies("/api/v1/worker/connectors/claim", &[]));
        assert!(!applies("/api/v1/agent/x", &h(&[("x-llm-wiki-worker", "t")])));
        assert!(!applies("/api/v1/health", &[]));
        assert!(!applies("/assets/app.js", &[]));
    }
}
