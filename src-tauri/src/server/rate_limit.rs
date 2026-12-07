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
//! - **Shared by every instance.** The bucket lives in Postgres (unlogged
//!   table `llmwiki_rate_buckets`, one row per caller, updated in one
//!   statement), so behind a load balancer a caller gets the limit once, not
//!   once per instance. Each instance also keeps its own bucket and checks it
//!   first: a caller over the limit on this instance alone is over it
//!   overall, and is turned away without a database round trip.
//! - **Fails open.** If the shared check can't finish within
//!   `SHARED_WAIT` (database down or busy), the instance's own bucket
//!   decides.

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
    shared_calls: std::sync::atomic::AtomicUsize,
}

impl Limiter {
    pub(crate) fn new(limits: Limits) -> Self {
        Self { limits, buckets: Mutex::new((HashMap::new(), 0)), shared_calls: Default::default() }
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

/// How long a request waits for the shared check before its instance's own
/// bucket decides alone.
const SHARED_WAIT: std::time::Duration = std::time::Duration::from_millis(250);

const SHARED_SCHEMA: &str = "CREATE UNLOGGED TABLE IF NOT EXISTS llmwiki_rate_buckets (
    caller bigint PRIMARY KEY,
    tokens double precision NOT NULL,
    at timestamptz NOT NULL,
    allowed boolean NOT NULL DEFAULT true
)";

/// Refill by the time since the last request, then take one token if there
/// is one: one statement, so instances racing on a caller's row queue on its
/// row lock and each sees the other's take.
const SHARED_TAKE: &str = "INSERT INTO llmwiki_rate_buckets AS b (caller, tokens, at, allowed) VALUES ($1::bigint, $2::float8 - 1, now(), true) \
     ON CONFLICT (caller) DO UPDATE SET \
       allowed = LEAST($2::float8, b.tokens + GREATEST(0, EXTRACT(EPOCH FROM now() - b.at)::float8) * $3::float8) >= 1, \
       tokens = LEAST($2::float8, b.tokens + GREATEST(0, EXTRACT(EPOCH FROM now() - b.at)::float8) * $3::float8) \
         - CASE WHEN LEAST($2::float8, b.tokens + GREATEST(0, EXTRACT(EPOCH FROM now() - b.at)::float8) * $3::float8) >= 1 THEN 1 ELSE 0 END, \
       at = GREATEST(b.at, now()) \
     RETURNING allowed, tokens";

/// The shared bucket's answer for `caller`: `Ok` to go ahead or `Err(seconds)`.
pub(crate) async fn shared_check(client: &tokio_postgres::Client, caller: u64, limits: Limits) -> Result<Result<(), u64>, tokio_postgres::Error> {
    crate::commands::source_index::ensure_once(client, "rate_limit", SHARED_SCHEMA).await?;
    let row = client.query_one(SHARED_TAKE, &[&(caller as i64), &limits.burst, &limits.per_second]).await?;
    let (allowed, tokens): (bool, f64) = (row.get(0), row.get(1));
    Ok(if allowed { Ok(()) } else { Err(((1.0 - tokens) / limits.per_second).ceil().max(1.0) as u64) })
}

/// Callers idle this long are dropped from the shared table, by whichever
/// instance happens to sweep.
async fn sweep_shared(client: &tokio_postgres::Client) {
    let sql = format!("DELETE FROM llmwiki_rate_buckets WHERE at < now() - interval '{} seconds'", IDLE_SECONDS as i64);
    if let Err(err) = client.execute(sql.as_str(), &[]).await {
        eprintln!("[rate] sweeping idle callers failed: {err}");
    }
}

/// The check every limited request goes through: this instance's bucket,
/// then the shared one in Postgres (when it answers in time).
pub(crate) async fn check(limiter: &Limiter, caller: u64) -> Result<(), u64> {
    limiter.check(caller, Instant::now())?;
    let shared = async {
        let client = crate::commands::source_index::side_client(SHARED_WAIT).await?;
        let answer = shared_check(&client, caller, limiter.limits).await;
        if limiter.shared_calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % SWEEP_EVERY == SWEEP_EVERY - 1 {
            sweep_shared(&client).await;
        }
        match answer {
            Ok(answer) => Some(answer),
            Err(err) => {
                eprintln!("[rate] shared limit unavailable, using this instance's: {err}");
                None
            }
        }
    };
    match tokio::time::timeout(SHARED_WAIT, shared).await {
        Ok(Some(answer)) => answer,
        _ => Ok(()),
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

    /// Two instances share one bucket per caller: what one spends, the
    /// other can't spend again. Needs LLM_WIKI_TEST_PG_URL.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn instances_share_the_limit_through_postgres() {
        use crate::commands::source_index::{active_client, set_active_config, SourceIndexConfig};
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else { return };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let limits = Limits { per_second: 0.01, burst: 4.0 };
        let caller: u64 = rand_caller();
        let (a, b) = (Limiter::new(limits), Limiter::new(limits));
        for i in 0..4 {
            let instance = if i % 2 == 0 { &a } else { &b };
            assert!(check(instance, caller).await.is_ok(), "request {i} is within the burst");
        }
        // Each instance alone has spent only 2 of 4; together they've spent all.
        let wait = check(&a, caller).await.expect_err("the shared bucket is empty");
        assert!(wait >= 1);
        assert!(check(&b, caller).await.is_err(), "the other instance agrees");
        assert!(check(&b, caller ^ 1).await.is_ok(), "another caller has its own bucket");
        let client = active_client().await.unwrap();
        client.execute("DELETE FROM llmwiki_rate_buckets WHERE caller = ANY($1)", &[&vec![caller as i64, (caller ^ 1) as i64]]).await.unwrap();
    }

    fn rand_caller() -> u64 {
        let id = uuid::Uuid::new_v4();
        u64::from_le_bytes(id.as_bytes()[..8].try_into().unwrap())
    }
}
