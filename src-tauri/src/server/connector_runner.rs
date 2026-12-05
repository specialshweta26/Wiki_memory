//! The managed connector runner: the server starts
//! `python -m llmwiki.connector_worker` itself, so connectors work without
//! anyone opening a terminal, and restarts it if it stops.
//!
//! - Python: `LLM_WIKI_CONNECTOR_PYTHON`, else the first of `python3` /
//!   `python` that can import `llmwiki` and `dlt` (the SDK beside the web
//!   files is put on its path in a source checkout).
//! - Off with `LLM_WIKI_CONNECTOR_RUNNER=off` (runners elsewhere still work).
//! - Folders it may read: `LLM_WIKI_CONNECTOR_ROOTS`; unset, the home folder
//!   when the server only listens on this machine, otherwise none.
//! - Its state shows in Settings → Connectors (`status`).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::ServerConfig;

fn state() -> &'static Mutex<Value> {
    static STATE: OnceLock<Mutex<Value>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(json!({ "state": "off", "detail": "not started" })))
}

fn set(state_name: &str, detail: impl Into<String>, extra: Value) {
    let mut value = json!({ "state": state_name, "detail": detail.into() });
    if let (Some(map), Some(more)) = (value.as_object_mut(), extra.as_object()) {
        map.extend(more.clone());
    }
    if let Ok(mut s) = state().lock() {
        *s = value;
    }
}

/// `{state: off|starting|running|restarting|unavailable, detail, python?, roots?}`.
pub fn status() -> Value {
    state().lock().map(|s| s.clone()).unwrap_or(Value::Null)
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// The SDK in a source checkout (`<repo>/sdk/python` beside `<repo>/dist-web`).
fn checkout_sdk(config: &ServerConfig) -> Option<PathBuf> {
    let web = config.web_dir.canonicalize().ok()?;
    let sdk = web.parent()?.join("sdk").join("python");
    sdk.join("llmwiki").join("connector_worker.py").is_file().then_some(sdk)
}

fn python_path(sdk: Option<&Path>) -> Option<String> {
    let sdk = sdk?.to_string_lossy().to_string();
    Some(match env("PYTHONPATH") {
        Some(existing) => format!("{sdk}:{existing}"),
        None => sdk,
    })
}

/// A Python that can run connectors, with the reason when none can.
fn find_python(sdk: Option<&Path>) -> Result<String, String> {
    let candidates: Vec<String> = match env("LLM_WIKI_CONNECTOR_PYTHON") {
        Some(p) => vec![p],
        None => vec!["python3".into(), "python".into()],
    };
    let mut tried = Vec::new();
    for python in candidates {
        let mut cmd = Command::new(&python);
        cmd.args(["-c", "import llmwiki.connector_worker, dlt"]).stdout(Stdio::null()).stderr(Stdio::null());
        if let Some(path) = python_path(sdk) {
            cmd.env("PYTHONPATH", path);
        }
        match cmd.status() {
            Ok(s) if s.success() => return Ok(python),
            Ok(_) => tried.push(format!("{python} (cannot import llmwiki and dlt)")),
            Err(_) => tried.push(format!("{python} (not found)")),
        }
    }
    Err(format!(
        "No Python with the connector runner was found: tried {}. Install it with `pip install \"llmwiki[dlt]\"` (plus your database's driver) and set LLM_WIKI_CONNECTOR_PYTHON to that Python.",
        tried.join(", ")
    ))
}

/// The address the runner reaches this server on.
fn server_url(config: &ServerConfig) -> String {
    if let Some(url) = &config.internal_url {
        return url.clone();
    }
    let bind = config.bind.replace("0.0.0.0", "127.0.0.1").replace("[::]", "[::1]");
    format!("http://{bind}")
}

fn listens_locally(bind: &str) -> bool {
    bind.starts_with("127.") || bind.starts_with("localhost") || bind.starts_with("[::1]")
}

/// Folders connectors may read: the setting, or home on a local-only server.
fn roots(config: &ServerConfig) -> Option<String> {
    env("LLM_WIKI_CONNECTOR_ROOTS").or_else(|| listens_locally(&config.bind).then(|| env("HOME")).flatten())
}

/// Start supervising the runner in the background (returns at once).
pub fn start(config: &Arc<ServerConfig>) {
    if env("LLM_WIKI_CONNECTOR_RUNNER").is_some_and(|v| matches!(v.to_lowercase().as_str(), "off" | "0" | "false" | "no")) {
        set("off", "Turned off (LLM_WIKI_CONNECTOR_RUNNER=off); connectors run only on runners started elsewhere.", json!({}));
        return;
    }
    let Some(token) = config.worker_token.clone() else {
        set("unavailable", "Set LLM_WIKI_WORKER_TOKEN (24+ characters) so the server can start its connector runner.", json!({}));
        return;
    };
    let config = config.clone();
    std::thread::spawn(move || supervise(&config, &token));
}

fn supervise(config: &ServerConfig, token: &str) {
    let sdk = checkout_sdk(config);
    let python = match find_python(sdk.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("[connectors] {e}");
            set("unavailable", e, json!({}));
            return;
        }
    };
    let roots = roots(config);
    let state_dir = env("LLM_WIKI_CONNECTOR_STATE").map(PathBuf::from).unwrap_or_else(|| config.data_dir.join("connector-state"));
    let info = json!({ "python": python, "roots": roots.clone().unwrap_or_default() });
    let mut backoff = Duration::from_secs(2);
    loop {
        set("starting", "Starting the connector runner…", info.clone());
        let mut cmd = Command::new(&python);
        cmd.args(["-m", "llmwiki.connector_worker"])
            .env("LLM_WIKI_SERVER_URL", server_url(config))
            .env("LLM_WIKI_WORKER_TOKEN", token)
            .env("LLM_WIKI_CONNECTOR_STATE", &state_dir)
            .env("LLM_WIKI_CONNECTOR_POLL", env("LLM_WIKI_CONNECTOR_POLL").unwrap_or_else(|| "2".into()))
            .env("LLM_WIKI_PARENT_PID", std::process::id().to_string())
            .env("LLM_WIKI_CONNECTOR_MANAGED", "1")
            .env("RUNTIME__DLTHUB_TELEMETRY", "false")
            .stdin(Stdio::null());
        match &roots {
            Some(r) => cmd.env("LLM_WIKI_CONNECTOR_ROOTS", r),
            None => cmd.env_remove("LLM_WIKI_CONNECTOR_ROOTS"),
        };
        if let Some(path) = python_path(sdk.as_deref()) {
            cmd.env("PYTHONPATH", path);
        }
        let started = Instant::now();
        match cmd.spawn() {
            Ok(mut child) => {
                eprintln!("[connectors] runner started ({python}, pid {})", child.id());
                set("running", "The server runs connectors itself.", info.clone());
                let code = child.wait().map(|s| s.to_string()).unwrap_or_else(|e| e.to_string());
                eprintln!("[connectors] runner stopped: {code}");
                if started.elapsed() > Duration::from_secs(60) {
                    backoff = Duration::from_secs(2);
                }
                set("restarting", format!("The connector runner stopped ({code}); restarting."), info.clone());
            }
            Err(e) => {
                eprintln!("[connectors] cannot start runner: {e}");
                set("restarting", format!("Cannot start the connector runner: {e}"), info.clone());
            }
        }
        std::thread::sleep(backoff);
        backoff = (backoff * 2).min(Duration::from_secs(60));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_servers_reach_themselves_and_may_read_home() {
        let config = ServerConfig { bind: "0.0.0.0:8080".into(), ..Default::default() };
        assert_eq!(server_url(&config), "http://127.0.0.1:8080");
        assert!(!listens_locally(&config.bind));
        assert!(listens_locally("127.0.0.1:8080"));
        let internal = ServerConfig { internal_url: Some("http://wiki:8080".into()), ..Default::default() };
        assert_eq!(server_url(&internal), "http://wiki:8080");
    }
}
