//! Async HTTP front end (axum on tokio).
//!
//! Connections, request bodies and the event endpoints are async, so an open
//! tab waiting for events costs memory, not a thread. Every other request runs
//! the existing synchronous router on the blocking pool, at most
//! `LLM_WIKI_WORKERS` at a time; requests beyond that wait briefly and are
//! then turned away with 503 rather than piling up.

use std::convert::Infallible;
use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderName, HeaderValue, StatusCode as HttpStatus};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::Router;
use futures::StreamExt;
use serde_json::json;
use tokio::sync::Semaphore;

use super::{error, event_user, events, json_reply, route, Ctx, Reply, ServerConfig, EVENT_WAIT, MAX_JSON_BODY, MAX_UPLOAD};

/// How long a request may wait for a free handler before it gets 503.
const QUEUE_WAIT: Duration = Duration::from_secs(30);
/// Responses up to this size are read whole; larger or unsized ones stream.
const BUFFER_LIMIT: usize = 8 * 1024 * 1024;
/// After a stop signal, how long requests in flight may take before the
/// process exits anyway (`LLM_WIKI_SHUTDOWN_GRACE`, seconds, default 20).
fn shutdown_grace() -> Duration {
    Duration::from_secs(std::env::var("LLM_WIKI_SHUTDOWN_GRACE").ok().and_then(|v| v.parse().ok()).unwrap_or(20))
}

static SHUTTING_DOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn shutdown_notify() -> &'static tokio::sync::Notify {
    static NOTIFY: std::sync::OnceLock<tokio::sync::Notify> = std::sync::OnceLock::new();
    NOTIFY.get_or_init(tokio::sync::Notify::new)
}

/// True once the server has been asked to stop.
pub(crate) fn shutting_down() -> bool {
    SHUTTING_DOWN.load(std::sync::atomic::Ordering::SeqCst)
}

fn begin_shutdown() {
    SHUTTING_DOWN.store(true, std::sync::atomic::Ordering::SeqCst);
    shutdown_notify().notify_waiters();
}

/// Resolves when shutdown starts (at once if it already has).
async fn shutdown_started() {
    loop {
        let notified = shutdown_notify().notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if shutting_down() {
            return;
        }
        notified.await;
    }
}

#[derive(Clone)]
struct AppState {
    config: Arc<ServerConfig>,
    handlers: Arc<Semaphore>,
    mcp: Option<super::mcp::Proxy>,
}

pub(super) async fn serve(config: Arc<ServerConfig>) -> Result<(), String> {
    let listener = tokio::net::TcpListener::bind(&config.bind)
        .await
        .map_err(|e| format!("cannot listen on {}: {e}", config.bind))?;
    eprintln!(
        "[server] Agilitas-Mind listening on http://{} (web files: {}; {} request handlers)",
        config.bind,
        config.web_dir.display(),
        config.workers.max(2)
    );
    let address = listener.local_addr().map_err(|err| format!("could not read server address: {err}"))?;
    let (mcp, _mcp_child) = match super::mcp::start(address).await {
        Ok(Some((proxy, child))) => (Some(proxy), Some(child)),
        Ok(None) => (None, None),
        Err(err) => {
            eprintln!("[mcp] {err}");
            (None, None)
        }
    };
    let state = AppState { handlers: Arc::new(Semaphore::new(config.workers.max(2))), config, mcp };
    let app = Router::new().fallback(entry).with_state(state);
    let server = axum::serve(listener, app).with_graceful_shutdown(async {
        shutdown_signal().await;
        // Event streams and long-polls end now, so they do not hold the drain open.
        begin_shutdown();
    });
    let result = tokio::select! {
        result = server => result.map_err(|e| format!("server stopped: {e}")),
        _ = async { shutdown_started().await; tokio::time::sleep(shutdown_grace()).await } => {
            eprintln!("[server] requests still open after {}s; exiting anyway", shutdown_grace().as_secs());
            Ok(())
        }
    };
    // Stop the connector runner so it does not outlive the server.
    tokio::task::spawn_blocking(super::connector_runner::stop).await.ok();
    tokio::task::spawn_blocking(super::mineru::stop).await.ok();
    eprintln!("[server] stopped");
    result
}

/// Stop taking new connections on Ctrl-C or SIGTERM (rolling deploys) and let
/// requests in flight finish.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = term => {},
    }
    eprintln!("[server] shutting down: finishing requests in flight");
}

/// The parts of a request the synchronous router needs, owned so they can
/// move to a blocking thread.
struct Parts {
    method: tiny_http::Method,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
}

impl Parts {
    fn ctx<'a>(&self, config: &'a ServerConfig) -> Ctx<'a> {
        Ctx { method: self.method.clone(), path: self.path.clone(), query: self.query.clone(), headers: self.headers.clone(), config }
    }
}

async fn entry(State(state): State<AppState>, request: Request) -> Response {
    let (head, body) = request.into_parts();
    let Ok(method) = head.method.as_str().parse::<tiny_http::Method>() else {
        return HttpStatus::METHOD_NOT_ALLOWED.into_response();
    };
    let target = head.uri.path_and_query().map(|p| p.as_str()).unwrap_or("/");
    let (path, query) = target.split_once('?').map(|(p, q)| (p.to_string(), q.to_string())).unwrap_or((target.to_string(), String::new()));
    let headers: Vec<(String, String)> = head
        .headers
        .iter()
        .map(|(k, v)| (k.as_str().to_ascii_lowercase(), String::from_utf8_lossy(v.as_bytes()).to_string()))
        .collect();
    let parts = Parts { method, path, query, headers };

    if parts.method == tiny_http::Method::Get && (parts.path == "/api/v1/events" || parts.path == "/api/v1/events/stream") {
        return events_entry(state, parts).await;
    }

    // Per-caller limit, before sign-in and before taking a handler.
    // An API key's own limits and daily quota replace the server's.
    let rate_limited = parts.path == "/mcp" || super::rate_limit::applies(&parts.path, &parts.headers);
    if rate_limited {
        use super::rate_limit as rl;
        let caller = rl::caller(&parts.headers);
        let decision = match rl::api_key(&parts.headers) {
            Some(key) => rl::for_key(caller, key, parts.path != "/mcp").await.0,
            None => rl::Decision { limits: rl::global().limits(), quota_left: None },
        };
        let refusal = if decision.quota_left == Some(false) {
            Some(("This API key's daily request quota is used up; it resets at 00:00 UTC", rl::seconds_to_utc_midnight()))
        } else if let Some(limits) = decision.limits {
            rl::check(rl::global(), caller, limits).await.err().map(|wait| ("Too many requests; slow down", wait))
        } else {
            None
        };
        if let Some((message, wait)) = refusal {
            let mut response = convert(error(429, message)).await;
            if let Ok(value) = HeaderValue::from_str(&wait.to_string()) {
                response.headers_mut().insert("retry-after", value);
            }
            return response;
        }
    }

    let limit = match parts.path.as_str() {
        "/api/v1/upload" => MAX_UPLOAD,
        "/mcp" => 16 * 1024 * 1024,
        _ => MAX_JSON_BODY,
    };
    let declared = head.headers.get("content-length").and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<usize>().ok());
    if declared.is_some_and(|n| n > limit) {
        return convert(error(413, "Request body is too large")).await;
    }
    let body = match axum::body::to_bytes(body, limit).await {
        Ok(bytes) => bytes.to_vec(),
        Err(_) => return convert(error(413, "Request body is too large or could not be read")).await,
    };

    // The MCP tools call the agent API. Leave its blocking handlers free
    // while the loopback transport is processing a request.
    if parts.path == "/mcp" {
        return super::mcp::forward(state.mcp.as_ref(), parts.ctx(&state.config), &head.headers, body).await;
    }

    let permit = match tokio::time::timeout(QUEUE_WAIT, state.handlers.clone().acquire_owned()).await {
        Ok(Ok(permit)) => permit,
        _ => return convert(error(503, "The server is busy; try again shortly")).await,
    };
    let config = state.config.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let ctx = parts.ctx(&config);
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| route(&ctx, body))).unwrap_or_else(|_| error(500, "Internal error"))
    })
    .await;
    match result {
        Ok(reply) => convert(reply).await,
        Err(_) => convert(error(500, "Internal error")).await,
    }
}

/// `GET /api/v1/events` (long-poll) and `GET /api/v1/events/stream`
/// (Server-Sent Events). Sign-in is checked on the blocking pool; the wait
/// itself is async.
async fn events_entry(state: AppState, parts: Parts) -> Response {
    // The sign-in check counts against the handler limit like any request;
    // the wait for events afterwards does not.
    let permit = match tokio::time::timeout(QUEUE_WAIT, state.handlers.clone().acquire_owned()).await {
        Ok(Ok(permit)) => permit,
        _ => return convert(error(503, "The server is busy; try again shortly")).await,
    };
    let config = state.config.clone();
    let (parts, user) = match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let user = event_user(&parts.ctx(&config));
        (parts, user)
    })
    .await
    {
        Ok((parts, Ok(user))) => (parts, user),
        Ok((_, Err(reply))) => return convert(reply).await,
        Err(_) => return convert(error(500, "Internal error")).await,
    };
    let ctx = parts.ctx(&state.config);
    let after: Option<u64> = ctx.param("after").and_then(|v| v.parse().ok());
    if parts.path == "/api/v1/events" {
        let body = match after {
            None => json!({ "ok": true, "events": [], "cursor": events::cursor(&user) }),
            Some(after) => {
                let (list, cursor) = tokio::select! {
                    polled = events::poll_async(&user, after, EVENT_WAIT) => polled,
                    _ = shutdown_started() => (Vec::new(), after),
                };
                json!({ "ok": true, "events": list, "cursor": cursor })
            }
        };
        return convert(json_reply(200, body)).await;
    }
    // A reconnecting EventSource sends the last id it saw.
    let resume = ctx.header("last-event-id").and_then(|v| v.parse().ok()).or(after);
    let start = resume.unwrap_or_else(|| events::cursor(&user));
    let stream = futures::stream::unfold((user, start), |(user, after)| async move {
        let (list, cursor) = events::poll_async(&user, after, EVENT_WAIT).await;
        let items: Vec<Result<SseEvent, Infallible>> = list
            .iter()
            .map(|e| Ok(SseEvent::default().id(e.id.to_string()).data(serde_json::to_string(e).unwrap_or_default())))
            .collect();
        Some((futures::stream::iter(items), (user, cursor)))
    })
    .flatten()
    // End the stream when the server stops; the browser reconnects to another instance.
    .take_until(shutdown_started());
    let mut response = Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))).into_response();
    let headers = response.headers_mut();
    headers.insert("cache-control", HeaderValue::from_static("no-store"));
    // Tell proxies (nginx) not to buffer the stream.
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    response
}

/// A router reply (tiny_http types) as an axum response. Bodies of known,
/// moderate size are read whole; others stream from a blocking thread.
async fn convert(reply: Reply) -> Response {
    let status = HttpStatus::from_u16(reply.status_code().0).unwrap_or(HttpStatus::INTERNAL_SERVER_ERROR);
    let headers: Vec<(HeaderName, HeaderValue)> = reply
        .headers()
        .iter()
        .filter_map(|h| {
            let name = HeaderName::from_bytes(h.field.as_str().as_str().as_bytes()).ok()?;
            if name == "content-length" || name == "transfer-encoding" || name == "connection" {
                return None;
            }
            Some((name, HeaderValue::from_bytes(h.value.as_str().as_bytes()).ok()?))
        })
        .collect();
    let length = reply.data_length();
    let mut reader = reply.into_reader();
    let body = match length {
        Some(n) if n <= BUFFER_LIMIT => {
            let read = tokio::task::spawn_blocking(move || {
                let mut buf = Vec::with_capacity(n);
                reader.read_to_end(&mut buf).map(|_| buf)
            })
            .await;
            match read {
                Ok(Ok(buf)) => Body::from(buf),
                _ => return HttpStatus::INTERNAL_SERVER_ERROR.into_response(),
            }
        }
        _ => {
            let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(8);
            tokio::task::spawn_blocking(move || {
                let mut chunk = vec![0u8; 64 * 1024];
                loop {
                    match reader.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            if tx.blocking_send(Ok(chunk[..n].to_vec())).is_err() {
                                break;
                            }
                        }
                        Err(e) => {
                            let _ = tx.blocking_send(Err(e));
                            break;
                        }
                    }
                }
            });
            Body::from_stream(futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|item| (item, rx)) }))
        }
    };
    let mut response = Response::new(body);
    *response.status_mut() = status;
    let out = response.headers_mut();
    for (name, value) in headers {
        out.append(name, value);
    }
    response
}
