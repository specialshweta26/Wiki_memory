//! Private Node MCP transport. The public web service authenticates the
//! HTTP request before handing it to the managed loopback child.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::Semaphore;

use super::{env, tenancy, Ctx};

#[derive(Clone)]
pub(super) struct Proxy {
    client: reqwest::Client,
    url: String,
    secret: String,
    requests: Arc<Semaphore>,
}

pub(super) async fn start(listener: SocketAddr) -> Result<Option<(Proxy, Child)>, String> {
    let Some(entry) = env("LLM_WIKI_MCP_ENTRY") else { return Ok(None) };
    let ip = match listener.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    let api = SocketAddr::new(ip, listener.port());
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(180))
        .build()
        .map_err(|err| err.to_string())?;
    let secret = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    let mut child = Command::new("node")
        .arg(entry)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("LLM_WIKI_MCP_API_URL", format!("http://{api}"))
        .env("LLM_WIKI_MCP_PROXY_SECRET", &secret)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|err| format!("could not start Node MCP server: {err}"))?;
    let mut stdout = BufReader::new(child.stdout.take().ok_or("MCP stdout unavailable")?);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), stdout.read_line(&mut line))
        .await
        .map_err(|_| "MCP startup timed out")?
        .map_err(|err| err.to_string())?;
    let port = line.trim().parse::<u16>().map_err(|_| "MCP did not report a TCP port")?;
    let url = format!("http://127.0.0.1:{port}/mcp");
    eprintln!("[mcp] ready at /mcp");
    Ok(Some((Proxy { client, url, secret, requests: Arc::new(Semaphore::new(16)) }, child)))
}

/// 401 pointing MCP clients at the OAuth sign-in (see `oauth`).
fn unauthorized(base: &str) -> Response {
    let mut response = (StatusCode::UNAUTHORIZED, "Sign in to Memoryx (OAuth) or send a personal Memoryx API key").into_response();
    let challenge = format!("Bearer resource_metadata=\"{}\"", super::oauth::resource_metadata_url(base));
    if let Ok(value) = HeaderValue::from_str(&challenge) {
        response.headers_mut().insert(header::WWW_AUTHENTICATE, value);
    }
    response
}

pub(super) async fn forward(
    proxy: Option<&Proxy>,
    ctx: Ctx<'_>,
    headers: &HeaderMap,
    body: Vec<u8>,
) -> Response {
    if ctx.header("origin").is_some_and(|origin| {
        ctx.config.public_url.as_deref().map_or_else(|| !ctx.same_origin(), |url| origin != url)
    }) {
        return (StatusCode::FORBIDDEN, "Origin is not allowed").into_response();
    }
    let Some(key) = ctx.header("authorization")
        .and_then(|value| value.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, key)| key.trim())
        .filter(|key| key.starts_with(tenancy::KEY_PREFIX))
    else {
        return unauthorized(&ctx.origin());
    };
    let Some(proxy) = proxy else {
        return (StatusCode::SERVICE_UNAVAILABLE, "MCP server is unavailable").into_response();
    };
    let Ok(_request) = proxy.requests.try_acquire() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "MCP server is busy").into_response();
    };
    match tenancy::authenticate(key).await {
        Ok(Some(_)) => {}
        Ok(None) => return unauthorized(&ctx.origin()),
        Err(_) => return (StatusCode::SERVICE_UNAVAILABLE, "Accounts are unavailable").into_response(),
    }
    if ctx.method != tiny_http::Method::Post {
        return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")]).into_response();
    }

    let mut request = proxy.client.post(&proxy.url)
        .bearer_auth(key)
        .header("x-memoryx-mcp-proxy", &proxy.secret)
        .body(body);
    for name in ["accept", "content-type", "mcp-protocol-version"] {
        if let Some(value) = headers.get(name) {
            request = request.header(name, value);
        }
    }
    let upstream = match request.send().await {
        Ok(response) => response,
        Err(_) => return (StatusCode::BAD_GATEWAY, "Could not reach the MCP server").into_response(),
    };
    let status = upstream.status();
    let content_type = upstream.headers().get(header::CONTENT_TYPE).cloned();
    let bytes = match upstream.bytes().await {
        Ok(bytes) => bytes,
        Err(_) => return (StatusCode::BAD_GATEWAY, "Could not read the MCP response").into_response(),
    };
    let mut response = Response::new(Body::from(bytes));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Some(value) = content_type {
        headers.insert(header::CONTENT_TYPE, value);
    }
    response
}
