//! Per-user event queues delivered to the browser by long-polling
//! (`GET /api/v1/events?after=N`). Replaces Tauri's `emit`/`listen` for the
//! standalone server: chat streaming, ingest and indexing progress.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;

const MAX_QUEUED: usize = 2_000;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Event {
    pub id: u64,
    pub event: String,
    pub payload: Value,
}

#[derive(Default)]
struct Queue {
    next_id: u64,
    events: VecDeque<Event>,
    /// Wakes this user's async waiters (long-polls and streams).
    notify: Arc<tokio::sync::Notify>,
}

struct Hub {
    queues: Mutex<HashMap<String, Queue>>,
    changed: Condvar,
}

fn hub() -> &'static Arc<Hub> {
    static HUB: OnceLock<Arc<Hub>> = OnceLock::new();
    HUB.get_or_init(|| Arc::new(Hub { queues: Mutex::new(HashMap::new()), changed: Condvar::new() }))
}

/// Queue an event for one user, on this instance and (with the bus
/// running) on every other instance.
pub fn emit(user_id: &str, event: &str, payload: Value) {
    if let Some(tx) = BUS.get() {
        let _ = tx.send((user_id.to_string(), event.to_string(), payload.clone()));
    }
    push_local(user_id, event, payload);
}

fn push_local(user_id: &str, event: &str, payload: Value) {
    let hub = hub();
    let mut waiters = None;
    if let Ok(mut queues) = hub.queues.lock() {
        let queue = queues.entry(user_id.to_string()).or_default();
        queue.next_id += 1;
        let id = queue.next_id;
        queue.events.push_back(Event { id, event: event.to_string(), payload });
        while queue.events.len() > MAX_QUEUED {
            queue.events.pop_front();
        }
        waiters = Some(queue.notify.clone());
    }
    hub.changed.notify_all();
    if let Some(waiters) = waiters {
        waiters.notify_waiters();
    }
}

/// Events after `after` and the next cursor, without waiting.
fn ready(queue: &Queue, after: u64) -> (Vec<Event>, u64) {
    // A client that never polled (or polled an earlier process) starts from the current end.
    let after = if after > queue.next_id { 0 } else { after };
    (queue.events.iter().filter(|e| e.id > after).cloned().collect(), queue.next_id)
}

/// Async form of [`poll`]: waits without holding a thread, so thousands of
/// open tabs cost only memory.
pub async fn poll_async(user_id: &str, after: u64, wait: Duration) -> (Vec<Event>, u64) {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let notify = match hub().queues.lock() {
            Ok(mut queues) => queues.entry(user_id.to_string()).or_default().notify.clone(),
            Err(_) => return (Vec::new(), after),
        };
        let notified = notify.notified();
        tokio::pin!(notified);
        // Register before looking, so an event pushed in between still wakes us.
        notified.as_mut().enable();
        let (list, cursor) = match hub().queues.lock() {
            Ok(mut queues) => ready(queues.entry(user_id.to_string()).or_default(), after),
            Err(_) => return (Vec::new(), after),
        };
        if !list.is_empty() {
            return (list, cursor);
        }
        if tokio::time::timeout_at(deadline, notified).await.is_err() {
            return (Vec::new(), cursor);
        }
    }
}

/// Events after `after`, waiting up to `wait` for the first one.
/// Returns the events and the id to pass next time.
pub fn poll(user_id: &str, after: u64, wait: Duration) -> (Vec<Event>, u64) {
    let hub = hub();
    let deadline = std::time::Instant::now() + wait;
    let mut queues = match hub.queues.lock() {
        Ok(q) => q,
        Err(_) => return (Vec::new(), after),
    };
    loop {
        let (list, cursor) = ready(queues.entry(user_id.to_string()).or_default(), after);
        if !list.is_empty() {
            return (list, cursor);
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return (Vec::new(), cursor);
        }
        queues = match hub.changed.wait_timeout(queues, deadline - now) {
            Ok((q, _)) => q,
            Err(_) => return (Vec::new(), after),
        };
    }
}

// ── Bus between instances (Postgres) ───────────────────────────────────
//
// Each event is written to `llmwiki_events` and announced with NOTIFY; every
// other instance fetches it and queues it locally. One sender task keeps the
// events of this instance in order (streamed chat text depends on it).

static BUS: OnceLock<tokio::sync::mpsc::UnboundedSender<(String, String, Value)>> = OnceLock::new();

fn instance_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| uuid::Uuid::new_v4().simple().to_string())
}

const BUS_SQL: &str = "CREATE TABLE IF NOT EXISTS llmwiki_events (
    id         bigserial   PRIMARY KEY,
    user_id    text        NOT NULL,
    event      text        NOT NULL,
    payload    text        NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now()
)";

/// Start relaying events between instances that share `database_url`.
pub fn start_bus(database_url: &str) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(String, String, Value)>();
    if BUS.set(tx).is_err() {
        return;
    }
    let rt = super::runtime();
    rt.spawn(async move {
        let mut sent: u64 = 0;
        while let Some((user, event, payload)) = rx.recv().await {
            let client = match crate::commands::source_index::active_client().await {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("[events] bus unavailable: {e}");
                    continue;
                }
            };
            if sent == 0 {
                let _ = client.batch_execute(BUS_SQL).await;
            }
            let result = client
                .execute(
                    "WITH e AS (INSERT INTO llmwiki_events (user_id, event, payload) VALUES ($1, $2, $3) RETURNING id) \
                     SELECT pg_notify('llmwiki_events', e.id::text || ':' || $4) FROM e",
                    &[&user, &event, &payload.to_string(), &instance_id()],
                )
                .await;
            if let Err(e) = result {
                eprintln!("[events] bus send failed: {e}");
            }
            sent += 1;
            if sent % 500 == 0 {
                let _ = client.execute("DELETE FROM llmwiki_events WHERE created_at < now() - interval '15 minutes'", &[]).await;
            }
        }
    });
    let url = database_url.to_string();
    rt.spawn(async move {
        let mut delay = 1u64;
        loop {
            match listen(&url).await {
                Ok(()) => delay = 1,
                Err(e) => eprintln!("[events] bus listener stopped: {e}; reconnecting"),
            }
            tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
            delay = (delay * 2).min(30);
        }
    });
}

async fn listen(url: &str) -> Result<(), String> {
    use futures::StreamExt;
    let (client, mut connection) = tokio_postgres::connect(url, tokio_postgres::NoTls)
        .await
        .map_err(|e| format!("connect: {e}"))?;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let pump = tokio::spawn(async move {
        let mut messages = futures::stream::poll_fn(move |cx| connection.poll_message(cx));
        while let Some(message) = messages.next().await {
            match message {
                Ok(tokio_postgres::AsyncMessage::Notification(n)) => {
                    let _ = tx.send(n.payload().to_string());
                }
                Ok(_) => {}
                Err(e) => {
                    eprintln!("[events] listener connection error: {e}");
                    break;
                }
            }
        }
    });
    client.batch_execute(BUS_SQL).await.map_err(|e| format!("bus table: {e}"))?;
    client.batch_execute("LISTEN llmwiki_events").await.map_err(|e| format!("listen: {e}"))?;
    while let Some(note) = rx.recv().await {
        let Some((id, origin)) = note.split_once(':') else { continue };
        if origin == instance_id() {
            continue;
        }
        let Ok(id) = id.parse::<i64>() else { continue };
        if let Ok(Some(row)) = client
            .query_opt("SELECT user_id, event, payload FROM llmwiki_events WHERE id = $1", &[&id])
            .await
        {
            let payload: Value = serde_json::from_str(row.get::<_, &str>(2)).unwrap_or(Value::Null);
            push_local(row.get::<_, &str>(0), row.get::<_, &str>(1), payload);
        }
    }
    pump.abort();
    Ok(())
}

/// Current cursor, so a new page only receives events emitted after it loads.
pub fn cursor(user_id: &str) -> u64 {
    hub().queues.lock().ok().and_then(|q| q.get(user_id).map(|q| q.next_id)).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_are_per_user_and_ordered() {
        let user = format!("u-{}", uuid::Uuid::new_v4());
        let other = format!("u-{}", uuid::Uuid::new_v4());
        let start = cursor(&user);
        emit(&user, "agent-event", serde_json::json!({"n": 1}));
        emit(&other, "agent-event", serde_json::json!({"n": 9}));
        emit(&user, "agent-event", serde_json::json!({"n": 2}));
        let (events, next) = poll(&user, start, Duration::from_millis(10));
        assert_eq!(events.iter().map(|e| e.payload["n"].as_i64().unwrap()).collect::<Vec<_>>(), vec![1, 2]);
        let (none, _) = poll(&user, next, Duration::from_millis(10));
        assert!(none.is_empty());
    }

    #[test]
    fn async_poll_wakes_and_times_out() {
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        let user = format!("u-{}", uuid::Uuid::new_v4());
        let start = cursor(&user);
        let u = user.clone();
        rt.block_on(async move {
            let (none, cur) = poll_async(&u, start, Duration::from_millis(30)).await;
            assert!(none.is_empty());
            assert_eq!(cur, start);
            let u2 = u.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                emit(&u2, "progress", serde_json::json!({"n": 7}));
            });
            let began = std::time::Instant::now();
            let (events, next) = poll_async(&u, start, Duration::from_secs(5)).await;
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].payload["n"], 7);
            assert_eq!(next, start + 1);
            assert!(began.elapsed() < Duration::from_secs(2));
        });
    }

    #[test]
    fn poll_wakes_when_an_event_arrives() {
        let user = format!("u-{}", uuid::Uuid::new_v4());
        let start = cursor(&user);
        let u = user.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            emit(&u, "progress", serde_json::json!({}));
        });
        let began = std::time::Instant::now();
        let (events, _) = poll(&user, start, Duration::from_secs(5));
        assert_eq!(events.len(), 1);
        assert!(began.elapsed() < Duration::from_secs(2));
    }
}
