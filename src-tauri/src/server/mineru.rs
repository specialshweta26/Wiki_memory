//! Self-hosted MinerU beside the server: PDFs parsed with layout, OCR,
//! tables and formulas instead of the text layer alone (PDFium).
//!
//! - **Off by default** (it installs PyTorch and downloads model weights).
//!   `LLM_WIKI_MINERU=managed`: the server installs MinerU
//!   (`mineru[all]==LLM_WIKI_MINERU_VERSION`, default 4.4.0) once into
//!   `<data>/mineru/venv` with a Python 3.11–3.14 (`LLM_WIKI_MINERU_PYTHON`,
//!   else the first found), runs `mineru-api` on 127.0.0.1
//!   (`LLM_WIKI_MINERU_PORT`, default 18765, or the next free port), restarts it if it stops, and
//!   stops it with the server. Natively, not in Docker: on a Mac, Docker
//!   cannot reach the GPU, and MinerU's own image targets NVIDIA GPUs.
//!   A URL uses a MinerU run elsewhere (a GPU machine).
//! - **Used by every server-side PDF import** (the ingest workers ask
//!   `/api/v1/worker/mineru`), through MinerU 4.4's task API at tier
//!   `LLM_WIKI_MINERU_TIER` (`standard`, or `advanced` for difficult
//!   documents). It uses the Mac's GPU (Metal) when present. If MinerU is
//!   not running, or fails on a file, the import reads it with PDFium.
//! - Model weights download on first use from Hugging Face
//!   (`MINERU_MODEL_SOURCE=modelscope` to use ModelScope).
//! - License: MinerU Open Source License (Apache 2.0 with extra terms; an
//!   online service built on it must say it uses MinerU).

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::ServerConfig;

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

#[derive(Clone, Default)]
struct Status {
    mode: String,
    state: String,
    message: String,
    endpoint: Option<String>,
}

fn status_cell() -> &'static Mutex<Status> {
    static S: OnceLock<Mutex<Status>> = OnceLock::new();
    S.get_or_init(Default::default)
}

fn set(state: &str, message: impl Into<String>) {
    let mut s = status_cell().lock().unwrap_or_else(|e| e.into_inner());
    s.state = state.to_string();
    s.message = message.into();
}

static CHILD: Mutex<Option<Child>> = Mutex::new(None);

/// MinerU 4.4's quality tier for PDFs: `standard` (default) or `advanced`
/// (difficult documents, slower).
fn tier() -> String {
    match env("LLM_WIKI_MINERU_TIER").as_deref().map(str::to_lowercase).as_deref() {
        Some("advanced") => "advanced".into(),
        _ => "standard".into(),
    }
}

/// Start (or connect to) MinerU in the background. Returns at once.
pub fn start(config: &Arc<ServerConfig>) {
    let mode = env("LLM_WIKI_MINERU").unwrap_or_else(|| "off".into());
    let lower = mode.to_lowercase();
    status_cell().lock().unwrap_or_else(|e| e.into_inner()).mode = if mode.starts_with("http") { "external".into() } else { lower.clone() };
    if mode.starts_with("http://") || mode.starts_with("https://") {
        let url = mode.trim_end_matches('/').to_string();
        status_cell().lock().unwrap_or_else(|e| e.into_inner()).endpoint = Some(url.clone());
        std::thread::spawn(move || wait_ready(&url, Duration::from_secs(60)));
        return;
    }
    if lower != "managed" {
        set("off", "Off (set LLM_WIKI_MINERU=managed to run MinerU with the server). PDFs are read with PDFium.");
        return;
    }
    let dir = std::fs::canonicalize(&config.data_dir).unwrap_or_else(|_| config.data_dir.clone()).join("mineru");
    std::thread::spawn(move || supervise(&dir));
}

/// Stop the managed MinerU (server shutdown).
pub fn stop() {
    if let Some(mut child) = CHILD.lock().unwrap_or_else(|e| e.into_inner()).take() {
        #[cfg(unix)]
        let _ = Command::new("kill").args(["-TERM", &child.id().to_string()]).status();
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = child.kill();
    }
}

/// Whether a MinerU answers at `url`: `/v1/health` (4.x), else `/health`.
fn healthy(url: &str) -> bool {
    let urls = [format!("{url}/v1/health"), format!("{url}/health")];
    super::block_on(async move {
        let Ok(client) = reqwest::Client::builder().timeout(Duration::from_secs(3)).build() else { return false };
        for u in &urls {
            if let Ok(r) = client.get(u).send().await {
                if r.status().is_success() {
                    // Another program may answer 200 on /health; MinerU says "ok".
                    let body: serde_json::Value = r.json().await.unwrap_or_default();
                    if body.get("status").and_then(|s| s.as_str()) == Some("ok") {
                        return true;
                    }
                }
            }
        }
        false
    })
}

fn wait_ready(url: &str, within: Duration) -> bool {
    set("starting", "Waiting for MinerU to answer…");
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if healthy(url) {
            set("ready", "");
            eprintln!("[mineru] ready at {url}");
            return true;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    set("unavailable", format!("MinerU at {url} did not answer; PDFs are read with PDFium."));
    false
}

/// A Python 3.11–3.14 to build MinerU's environment with.
fn find_python() -> Result<String, String> {
    let candidates: Vec<String> = env("LLM_WIKI_MINERU_PYTHON")
        .into_iter()
        .chain(["python3.13", "python3.12", "python3.11", "python3.14", "python3"].iter().map(|s| s.to_string()))
        .collect();
    for c in &candidates {
        let out = Command::new(c).args(["-c", "import sys; print(sys.version_info[0], sys.version_info[1])"]).output();
        if let Ok(out) = out {
            let v = String::from_utf8_lossy(&out.stdout);
            let mut it = v.split_whitespace().filter_map(|x| x.parse::<u32>().ok());
            if let (Some(3), Some(minor)) = (it.next(), it.next()) {
                if (11..=14).contains(&minor) {
                    return Ok(c.clone());
                }
            }
        }
    }
    Err("MinerU needs Python 3.11–3.14; set LLM_WIKI_MINERU_PYTHON to one".into())
}

fn venv_bin(dir: &Path, name: &str) -> PathBuf {
    if cfg!(windows) {
        dir.join("venv").join("Scripts").join(format!("{name}.exe"))
    } else {
        dir.join("venv").join("bin").join(name)
    }
}

/// Install MinerU into its own environment the first time (or when the
/// wanted version changes). Output goes to `<dir>/install.log`.
fn install(dir: &Path) -> Result<(), String> {
    let version = env("LLM_WIKI_MINERU_VERSION").unwrap_or_else(|| "4.4.0".into());
    let marker = dir.join("installed-version");
    if venv_bin(dir, "mineru-api").exists() && std::fs::read_to_string(&marker).is_ok_and(|v| v.trim() == version) {
        return Ok(());
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("MinerU folder {}: {e}", dir.display()))?;
    let log = std::fs::File::create(dir.join("install.log")).map_err(|e| format!("install log: {e}"))?;
    let python = find_python()?;
    set("installing", format!("Installing MinerU {version} (PyTorch and its libraries, about 1–2 GB, once)…"));
    eprintln!("[mineru] installing mineru[all]=={version} into {}", dir.join("venv").display());
    let run = |cmd: &mut Command, what: &str| -> Result<(), String> {
        let status = cmd
            .stdin(Stdio::null())
            .stdout(log.try_clone().map_err(|e| e.to_string())?)
            .stderr(log.try_clone().map_err(|e| e.to_string())?)
            .status()
            .map_err(|e| format!("{what}: {e}"))?;
        if status.success() { Ok(()) } else { Err(format!("{what} failed; see {}", dir.join("install.log").display())) }
    };
    if !venv_bin(dir, "python").exists() {
        run(Command::new(&python).args(["-m", "venv"]).arg(dir.join("venv")), "creating MinerU's Python environment")?;
    }
    let py = venv_bin(dir, "python");
    run(Command::new(&py).args(["-m", "pip", "install", "--upgrade", "pip"]), "updating pip")?;
    run(Command::new(&py).args(["-m", "pip", "install", &format!("mineru[all]=={version}")]), "installing MinerU")?;
    std::fs::write(&marker, &version).map_err(|e| format!("install marker: {e}"))?;
    Ok(())
}

/// Whether nothing listens on `port` (127.0.0.1).
fn port_free(port: u16) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// The configured port, or the next free one when something else (not a
/// MinerU) already uses it.
fn pick_port(wanted: u16) -> Option<u16> {
    (wanted..wanted.saturating_add(50)).find(|p| port_free(*p))
}

fn supervise(dir: &Path) {
    let wanted: u16 = env("LLM_WIKI_MINERU_PORT").and_then(|p| p.parse().ok()).unwrap_or(18765);
    let reuse = format!("http://127.0.0.1:{wanted}");
    // A MinerU left running (e.g. the server was killed) is reused.
    if healthy(&reuse) {
        status_cell().lock().unwrap_or_else(|e| e.into_inner()).endpoint = Some(reuse.clone());
        set("ready", "");
        eprintln!("[mineru] reusing the MinerU already answering at {reuse}");
        return;
    }
    if let Err(e) = install(dir) {
        eprintln!("[mineru] {e}");
        set("unavailable", format!("{e}. PDFs are read with PDFium."));
        return;
    }
    let mut backoff = Duration::from_secs(5);
    while !super::http::shutting_down() {
        let Some(port) = pick_port(wanted) else {
            set("unavailable", format!("No free port from {wanted}; PDFs are read with PDFium."));
            return;
        };
        if port != wanted {
            eprintln!("[mineru] port {wanted} is in use by another program; using {port}");
        }
        let port = port.to_string();
        let url = format!("http://127.0.0.1:{port}");
        status_cell().lock().unwrap_or_else(|e| e.into_inner()).endpoint = Some(url.clone());
        set("starting", "Starting MinerU…");
        let log = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("mineru-api.log"));
        let mut cmd = Command::new(venv_bin(dir, "mineru-api"));
        cmd.args(["--host", "127.0.0.1", "--port", &port]).stdin(Stdio::null());
        if let Ok(log) = log {
            if let Ok(err) = log.try_clone() {
                cmd.stdout(log).stderr(err);
            }
        }
        if let Some(device) = env("LLM_WIKI_MINERU_DEVICE") {
            cmd.env("MINERU_DEVICE_MODE", device);
        }
        let child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                set("unavailable", format!("Could not start mineru-api: {e}"));
                return;
            }
        };
        let pid = child.id();
        *CHILD.lock().unwrap_or_else(|e| e.into_inner()) = Some(child);
        eprintln!("[mineru] started mineru-api (pid {pid}) on {url}");
        let up = wait_ready(&url, Duration::from_secs(600));
        if up {
            backoff = Duration::from_secs(5);
        }
        // Watch it; if it exits, start it again (unless the server is
        // stopping). If it stops answering (3 health checks, 15 s apart),
        // imports go to PDFium at once and it is restarted.
        let mut ticks = 0u32;
        let mut misses = 0u32;
        loop {
            std::thread::sleep(Duration::from_secs(5));
            {
                let mut guard = CHILD.lock().unwrap_or_else(|e| e.into_inner());
                let Some(child) = guard.as_mut() else { return };
                if !matches!(child.try_wait(), Ok(None)) {
                    guard.take();
                    break;
                }
            }
            ticks += 1;
            if !up || ticks % 3 != 0 {
                continue;
            }
            if healthy(&url) {
                if misses > 0 {
                    set("ready", "");
                }
                misses = 0;
                continue;
            }
            misses += 1;
            if misses == 1 {
                // Not ready while unsure: new imports use PDFium meanwhile.
                set("starting", "MinerU is not answering; PDFs are read with PDFium until it does.");
            }
            if misses >= 3 {
                eprintln!("[mineru] mineru-api stopped answering at {url}; restarting it");
                set("starting", "MinerU stopped answering; restarting it. PDFs are read with PDFium meanwhile.");
                if let Some(mut child) = CHILD.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                break;
            }
        }
        if super::http::shutting_down() {
            break;
        }
        set("starting", format!("MinerU stopped; starting it again in {} s…", backoff.as_secs()));
        eprintln!("[mineru] mineru-api exited; restarting in {} s (log: {})", backoff.as_secs(), dir.join("mineru-api.log").display());
        std::thread::sleep(backoff);
        backoff = (backoff * 2).min(Duration::from_secs(300));
    }
}

/// What the Settings page shows.
pub fn status() -> Value {
    let s = status_cell().lock().unwrap_or_else(|e| e.into_inner()).clone();
    json!({
        "mode": if s.mode.is_empty() { "off" } else { s.mode.as_str() },
        "state": if s.state.is_empty() { "off" } else { s.state.as_str() },
        "message": s.message,
        "endpoint": s.endpoint,
        "engine": tier(),
    })
}

/// For ingest workers: the MinerU settings to parse PDFs with, when the
/// server's MinerU is ready (`None` lets each person's own setting apply).
pub fn worker_config() -> Option<Value> {
    let s = status_cell().lock().unwrap_or_else(|e| e.into_inner()).clone();
    if s.state != "ready" {
        return None;
    }
    let endpoint = s.endpoint?;
    Some(json!({
        "enabled": true,
        "backend": "local",
        "localEndpoint": endpoint,
        "localToken": env("LLM_WIKI_MINERU_TOKEN").unwrap_or_default(),
        // The task API (MinerU 4.4) picks its models by tier; the app's
        // client reaches it through an "-engine" backend, with effort as tier.
        "localBackend": "hybrid-engine",
        "localEffort": if tier() == "advanced" { "high" } else { "medium" },
        "localParseMethod": "auto",
        "localLanguage": env("LLM_WIKI_MINERU_LANG").unwrap_or_else(|| "en".into()),
        "localFormulaEnabled": true,
        "localTableEnabled": true,
        "localImageAnalysis": false,
        "localServerUrl": "",
        "token": "",
        "modelVersion": "pipeline",
    }))
}
