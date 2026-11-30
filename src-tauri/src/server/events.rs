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
}

struct Hub {
    queues: Mutex<HashMap<String, Queue>>,
    changed: Condvar,
}

fn hub() -> &'static Arc<Hub> {
    static HUB: OnceLock<Arc<Hub>> = OnceLock::new();
    HUB.get_or_init(|| Arc::new(Hub { queues: Mutex::new(HashMap::new()), changed: Condvar::new() }))
}

/// Queue an event for one user.
pub fn emit(user_id: &str, event: &str, payload: Value) {
    let hub = hub();
    if let Ok(mut queues) = hub.queues.lock() {
        let queue = queues.entry(user_id.to_string()).or_default();
        queue.next_id += 1;
        let id = queue.next_id;
        queue.events.push_back(Event { id, event: event.to_string(), payload });
        while queue.events.len() > MAX_QUEUED {
            queue.events.pop_front();
        }
    }
    hub.changed.notify_all();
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
        let queue = queues.entry(user_id.to_string()).or_default();
        // A client that never polled starts from the current end.
        let after = if after > queue.next_id { 0 } else { after };
        let ready: Vec<Event> = queue.events.iter().filter(|e| e.id > after).cloned().collect();
        let cursor = queue.next_id;
        if !ready.is_empty() {
            return (ready, cursor);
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
