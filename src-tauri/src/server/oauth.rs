//! OAuth sign-in for the MCP endpoint, so any MCP client (ChatGPT, Claude,
//! Cursor, Codex, …) connects by signing in to Memoryx instead of pasting an
//! API key, on any device.
//!
//! The MCP authorization flow (OAuth 2.1 with PKCE and dynamic client
//! registration):
//! - `/mcp` without a key answers 401 with `WWW-Authenticate: Bearer
//!   resource_metadata="…/.well-known/oauth-protected-resource"`.
//! - `GET /.well-known/oauth-protected-resource[/mcp]` names this server as
//!   the authorization server; `GET /.well-known/oauth-authorization-server`
//!   (also `openid-configuration`) describes it.
//! - `POST /oauth/register` registers a client (its name and redirect URIs).
//! - `GET /oauth/authorize` shows a consent page (with a sign-in form when
//!   the browser is not signed in); `POST /oauth/authorize` grants a one-time
//!   code (10 minutes) bound to the PKCE challenge.
//! - `POST /oauth/token` exchanges the code (with its `code_verifier`) for an
//!   access token: a personal API key labelled "Connected app: <client>",
//!   listed and revocable with the person's other keys. Signing in again from
//!   the same client replaces its key. Tokens do not expire until revoked.
//! - `POST /oauth/revoke` (RFC 7009) lets a client give its token back.
//!
//! Applications (a product with its own users, such as an assistant that keeps
//! its memory here) use the same flow for the agent API by asking for the API
//! permissions: `scope=users memory:read memory:write knowledge:read`. The
//! person picks one project on the consent page, and the token is a key with
//! those permissions in that project only. With `users` it is a service key:
//! the app names its users (`userId`) and each one's memory is kept apart.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tiny_http::{Header, Method};

use super::{auth, block_on, error, json_reply, percent_decode, reply, session_cookie, Ctx, Reply};
use crate::commands::source_index::active_client;
use crate::commands::tenancy;

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS llmwiki_oauth_clients (
    id            text        PRIMARY KEY,
    name          text        NOT NULL DEFAULT '',
    redirect_uris text[]      NOT NULL,
    created_at    timestamptz NOT NULL DEFAULT now()
);
CREATE TABLE IF NOT EXISTS llmwiki_oauth_codes (
    code_hash    text        PRIMARY KEY,
    client_id    text        NOT NULL,
    user_id      text        NOT NULL,
    redirect_uri text        NOT NULL,
    challenge    text        NOT NULL,
    scope        text        NOT NULL DEFAULT '',
    expires_at   timestamptz NOT NULL
);
CREATE TABLE IF NOT EXISTS llmwiki_oauth_grants (
    user_id    text        NOT NULL,
    client_id  text        NOT NULL,
    key_id     text        NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (user_id, client_id)
);
ALTER TABLE llmwiki_oauth_codes ADD COLUMN IF NOT EXISTS project_id text NOT NULL DEFAULT '';
"#;

/// What MCP clients ask for: the person's own access. Clients often ask for
/// every scope a server lists, so any of these wins over the ones below.
const SCOPES: &[&str] = &["memory", "wiki"];
/// The app acts for its own users, each kept apart (a service key).
const USERS_SCOPE: &str = "users";

/// What a request asks for.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Access {
    /// An MCP client: everything, as the person.
    Person,
    /// An application: these permissions, in one project the person picks.
    App { users: bool, scopes: Vec<String> },
}

pub(crate) fn access_for(scope: &str) -> Result<Access, String> {
    let asked: Vec<&str> = scope.split_whitespace().collect();
    let scopes: Vec<String> = tenancy::SCOPES.iter().filter(|s| asked.contains(s)).map(|s| s.to_string()).collect();
    let users = asked.contains(&USERS_SCOPE);
    if asked.iter().any(|s| SCOPES.contains(s)) || (scopes.is_empty() && !users) {
        return Ok(Access::Person);
    }
    if scopes.is_empty() {
        return Err(format!("The scope '{USERS_SCOPE}' needs at least one of {}", tenancy::SCOPES.join(", ")));
    }
    Ok(Access::App { users, scopes })
}

impl Access {
    /// The scope string a token response reports.
    fn granted(&self) -> String {
        match self {
            Access::Person => SCOPES.join(" "),
            Access::App { users, scopes } => {
                let mut out: Vec<&str> = if *users { vec![USERS_SCOPE] } else { vec![] };
                out.extend(scopes.iter().map(String::as_str));
                out.join(" ")
            }
        }
    }

    fn writes(&self) -> bool {
        matches!(self, Access::App { scopes, .. } if scopes.iter().any(|s| s.ends_with(":write")))
    }
}

const CODE_MINUTES: i32 = 10;

async fn client() -> Result<crate::commands::source_index::Db, String> {
    let client = active_client().await?;
    crate::commands::source_index::ensure_once(&client, "oauth", SCHEMA_SQL).await.map_err(|e| format!("oauth schema: {e}"))?;
    Ok(client)
}

/// Whether this request is for the OAuth endpoints.
pub(super) fn handles(path: &str) -> bool {
    path.starts_with("/.well-known/oauth-") || path.starts_with("/.well-known/openid-configuration") || path.starts_with("/oauth/")
}

/// The metadata URL `/mcp` points clients to when they have no key.
pub(super) fn resource_metadata_url(base: &str) -> String {
    format!("{base}/.well-known/oauth-protected-resource")
}

pub(super) fn route(ctx: &Ctx, body: &[u8]) -> Reply {
    if ctx.method == Method::Options {
        return cors(reply(204, Vec::new(), "text/plain", vec![]));
    }
    let base = ctx.origin();
    let path = ctx.path.as_str();
    match (&ctx.method, path) {
        (Method::Get, p) if p.starts_with("/.well-known/oauth-protected-resource") => cors(json_reply(200, protected_resource(&base))),
        (Method::Get, "/.well-known/oauth-authorization-server" | "/.well-known/openid-configuration")
        | (Method::Get, "/.well-known/oauth-authorization-server/mcp") => cors(json_reply(200, server_metadata(&base))),
        (Method::Post, "/oauth/register") => cors(register(body)),
        (Method::Get, "/oauth/authorize") => authorize_page(ctx, &form(&ctx.query), Viewer::Session, None),
        (Method::Post, "/oauth/authorize") => authorize_submit(ctx, body),
        (Method::Post, "/oauth/token") => cors(token(body)),
        (Method::Post, "/oauth/revoke") => cors(revoke(body)),
        _ => error(404, "Not found"),
    }
}

fn cors(mut response: Reply) -> Reply {
    for (k, v) in [
        ("Access-Control-Allow-Origin", "*"),
        ("Access-Control-Allow-Methods", "GET, POST, OPTIONS"),
        ("Access-Control-Allow-Headers", "Content-Type, Authorization, MCP-Protocol-Version"),
    ] {
        response.add_header(Header::from_bytes(k, v).unwrap());
    }
    response
}

pub(crate) fn protected_resource(base: &str) -> Value {
    json!({
        "resource": format!("{base}/mcp"),
        "authorization_servers": [base],
        "scopes_supported": SCOPES,
        "bearer_methods_supported": ["header"],
        "resource_name": "Memoryx",
    })
}

pub(crate) fn server_metadata(base: &str) -> Value {
    let scopes: Vec<&str> = SCOPES.iter().chain([&USERS_SCOPE]).chain(tenancy::SCOPES).copied().collect();
    json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/oauth/authorize"),
        "token_endpoint": format!("{base}/oauth/token"),
        "registration_endpoint": format!("{base}/oauth/register"),
        "revocation_endpoint": format!("{base}/oauth/revoke"),
        "revocation_endpoint_auth_methods_supported": ["none"],
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
        "scopes_supported": scopes,
    })
}

/// `application/x-www-form-urlencoded` (or a query string) as pairs.
pub(crate) fn form(raw: &str) -> Vec<(String, String)> {
    raw.split('&')
        .filter(|p| !p.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect()
}

fn get<'a>(pairs: &'a [(String, String)], name: &str) -> &'a str {
    pairs.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str()).unwrap_or("")
}

/// A redirect URI a client may register: https anywhere, http only to this
/// machine, or an app's own scheme (cursor://, vscode://, …).
pub(crate) fn redirect_allowed(uri: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(uri) else { return false };
    if url.fragment().is_some() {
        return false;
    }
    match url.scheme() {
        "https" => url.host_str().is_some(),
        "http" => matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]" | "::1")),
        "javascript" | "data" | "file" | "about" | "blob" | "vbscript" => false,
        _ => true,
    }
}

/// PKCE S256: base64url(sha256(verifier)) == challenge.
pub(crate) fn pkce_ok(verifier: &str, challenge: &str) -> bool {
    use base64::Engine;
    if verifier.len() < 43 || verifier.len() > 128 {
        return false;
    }
    let digest = Sha256::digest(verifier.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest) == challenge
}

fn oauth_error(status: u16, code: &str, description: &str) -> Reply {
    json_reply(status, json!({ "error": code, "error_description": description }))
}

fn register(body: &[u8]) -> Reply {
    let req: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let uris: Vec<String> = req.get("redirect_uris").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
    if uris.is_empty() || uris.len() > 10 || !uris.iter().all(|u| redirect_allowed(u)) {
        return oauth_error(400, "invalid_redirect_uri", "redirect_uris must be https URLs, http://localhost URLs or an app's own scheme");
    }
    let name: String = req.get("client_name").and_then(Value::as_str).unwrap_or("MCP client").trim().chars().take(80).collect();
    let id = format!("mcp_{}", uuid::Uuid::new_v4().simple());
    let saved = block_on(async {
        let client = client().await?;
        client
            .execute("INSERT INTO llmwiki_oauth_clients (id, name, redirect_uris) VALUES ($1, $2, $3)", &[&id, &name, &uris])
            .await
            .map_err(|e| format!("register: {e}"))
    });
    match saved {
        Ok(_) => json_reply(
            201,
            json!({
                "client_id": id, "client_name": name, "redirect_uris": uris, "token_endpoint_auth_method": "none",
                "grant_types": ["authorization_code"], "response_types": ["code"],
                "client_id_issued_at": chrono::Utc::now().timestamp(),
            }),
        ),
        Err(e) => oauth_error(503, "server_error", &e),
    }
}

struct Request {
    client_id: String,
    client_name: String,
    redirect_uri: String,
    state: String,
    challenge: String,
    scope: String,
    access: Access,
}

/// Check an authorization request; `Err` is a message to show (never a redirect to an unchecked URI).
fn check_request(pairs: &[(String, String)]) -> Result<Request, String> {
    if get(pairs, "response_type") != "code" {
        return Err("response_type must be code".into());
    }
    if get(pairs, "code_challenge").is_empty() || get(pairs, "code_challenge_method") != "S256" {
        return Err("PKCE with code_challenge_method=S256 is required".into());
    }
    let access = access_for(get(pairs, "scope"))?;
    let client_id = get(pairs, "client_id").to_string();
    let redirect_uri = get(pairs, "redirect_uri").to_string();
    let row = block_on(async {
        let client = client().await?;
        client
            .query_opt("SELECT name, redirect_uris FROM llmwiki_oauth_clients WHERE id = $1", &[&client_id])
            .await
            .map_err(|e| format!("authorize: {e}"))
    })?;
    let Some(row) = row else { return Err("Unknown client; register it first".into()) };
    let (name, uris): (String, Vec<String>) = (row.get(0), row.get(1));
    let redirect_uri = if redirect_uri.is_empty() && uris.len() == 1 { uris[0].clone() } else { redirect_uri };
    if !uris.contains(&redirect_uri) {
        return Err("redirect_uri is not one this client registered".into());
    }
    Ok(Request {
        client_id,
        client_name: name,
        redirect_uri,
        state: get(pairs, "state").to_string(),
        challenge: get(pairs, "code_challenge").to_string(),
        scope: get(pairs, "scope").to_string(),
        access,
    })
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

/// The projects this person can give an app: ones they can open, or edit when
/// the app wants to write. Their personal project comes first.
fn projects_for(identity: &tenancy::Identity, writes: bool) -> Result<Vec<(String, String)>, String> {
    let mut all = identity.workspaces.clone();
    all.extend(block_on(crate::commands::projects::access_entries(identity))?);
    all.sort_by_key(|w| w.workspace.kind != "personal");
    let mut out: Vec<(String, String)> = Vec::new();
    for w in all {
        if (!writes || w.role == "owner" || w.role == "editor") && !out.iter().any(|(id, _)| *id == w.workspace.id) {
            out.push((w.workspace.id, w.workspace.name));
        }
    }
    Ok(out)
}

fn signed_in(ctx: &Ctx) -> Option<tenancy::Identity> {
    let token = ctx.cookie(auth::SESSION_COOKIE)?;
    block_on(auth::session_identity(&token)).ok().flatten()
}

/// What the page's form may lead to. Browsers apply `form-action` to the
/// redirect after the form too, so the client's own address must be in it.
fn form_target(redirect_uri: &str) -> String {
    match reqwest::Url::parse(redirect_uri) {
        Ok(url) if matches!(url.scheme(), "http" | "https") => url.origin().ascii_serialization(),
        Ok(url) => format!("{}:", url.scheme()),
        Err(_) => String::new(),
    }
}

fn html(status: u16, body: String, redirect_uri: &str) -> Reply {
    let target = form_target(redirect_uri);
    reply(
        status,
        body.into_bytes(),
        "text/html; charset=utf-8",
        vec![
            Header::from_bytes("Cache-Control", "no-store").unwrap(),
            Header::from_bytes("Content-Security-Policy", format!("default-src 'none'; style-src 'unsafe-inline'; form-action 'self' {target}; frame-ancestors 'none'")).unwrap(),
            Header::from_bytes("X-Frame-Options", "DENY").unwrap(),
        ],
    )
}

fn page(title: &str, inner: &str) -> String {
    format!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>{title}</title>
<style>
:root{{--bg:#f6f6f4;--card:#fff;--fg:#1a1a1a;--muted:#666;--line:#ddd;--accent:#111;--accent-fg:#fff;--bad:#b42318}}
@media (prefers-color-scheme:dark){{:root{{--bg:#151515;--card:#1f1f1f;--fg:#eee;--muted:#aaa;--line:#333;--accent:#eee;--accent-fg:#111;--bad:#f97066}}}}
body{{margin:0;background:var(--bg);color:var(--fg);font:15px/1.5 system-ui,-apple-system,sans-serif;display:grid;place-items:center;min-height:100vh;padding:16px;box-sizing:border-box}}
main{{background:var(--card);border:1px solid var(--line);border-radius:12px;padding:24px;max-width:470px;width:100%;box-sizing:border-box}}
h1{{font-size:20px;margin:0 0 8px}} p{{color:var(--muted);margin:0 0 16px}} .bad{{color:var(--bad)}}
label{{display:block;font-size:13px;color:var(--muted);margin:10px 0 4px}}
input,select{{width:100%;box-sizing:border-box;padding:9px 10px;border:1px solid var(--line);border-radius:8px;background:transparent;color:var(--fg);font:inherit}}
ul{{margin:0 0 16px;padding-left:20px}} select option{{color:#111}} .link{{border:0;padding:0;text-decoration:underline;flex:none;color:var(--muted)}}
.row{{display:flex;flex-direction:row-reverse;gap:8px;margin-top:18px}} button{{flex:1;padding:10px;border-radius:8px;border:1px solid var(--line);background:transparent;color:var(--fg);font:inherit;cursor:pointer}}
button.primary{{background:var(--accent);color:var(--accent-fg);border-color:var(--accent)}}
</style></head><body><main>{inner}</main></body></html>"#
    )
}

/// Who is looking at the consent page.
enum Viewer {
    /// Whoever the browser's session says.
    Session,
    /// Just signed in on this page: the session cookie is only now being set.
    Now(tenancy::Identity),
    /// Asked to use another account.
    Other,
}

fn permission(scope: &str) -> &'static str {
    match scope {
        "memory:read" => "Read memories",
        "memory:write" => "Save, change and delete memories",
        "knowledge:read" => "Search and read documents and wiki pages",
        _ => "Add and change documents and records",
    }
}

fn consent(req: &Request, projects: &[(String, String)], chosen: &str) -> String {
    let name = escape(&req.client_name);
    let host = escape(&form_target(&req.redirect_uri));
    let Access::App { users, scopes } = &req.access else {
        return format!(
            "<p><strong>{name}</strong> will read and save your memories and use your wikis, as you. \
             You can disconnect it any time under API keys (\"Connected app: {name}\"). You will return to {host}.</p>"
        );
    };
    let list: String = scopes.iter().map(|s| format!("<li>{}</li>", permission(s))).collect();
    let whose = if *users { format!("<p>It works for its own users and keeps each one's memories apart. Admins of this Memoryx can read them.</p>") } else { String::new() };
    let options: String = projects
        .iter()
        .map(|(id, label)| format!("<option value=\"{}\"{}>{}</option>", escape(id), if id == chosen { " selected" } else { "" }, escape(label)))
        .collect();
    format!(
        "<p><strong>{name}</strong> asks to do this in one project:</p><ul>{list}</ul>{whose}\
         <label for=\"project\">Project</label><select id=\"project\" name=\"project\" required>{options}</select>\
         <p style=\"margin-top:16px\">You can disconnect it any time under API keys (\"Connected app: {name}\"). You will return to {host}.</p>"
    )
}

fn authorize_page(ctx: &Ctx, pairs: &[(String, String)], viewer: Viewer, problem: Option<&str>) -> Reply {
    let req = match check_request(pairs) {
        Ok(req) => req,
        Err(e) => return html(400, page("Cannot connect", &format!("<h1>Cannot connect</h1><p class=\"bad\">{}</p>", escape(&e))), ""),
    };
    let who = match viewer {
        Viewer::Session => signed_in(ctx),
        Viewer::Now(identity) => Some(identity),
        Viewer::Other => None,
    };
    let app = req.access != Access::Person;
    let name = escape(&req.client_name);
    let hidden: String = ["response_type", "client_id", "redirect_uri", "state", "code_challenge", "code_challenge_method", "scope", "resource"]
        .iter()
        .map(|k| format!("<input type=\"hidden\" name=\"{k}\" value=\"{}\">", escape(get(pairs, k))))
        .collect();
    let mut problem = problem.map(str::to_string);
    let mut can_allow = true;
    let mut projects = Vec::new();
    if let (true, Some(identity)) = (app, &who) {
        match projects_for(identity, req.access.writes()) {
            Ok(found) => projects = found,
            Err(e) => problem = Some(e),
        }
        if projects.is_empty() {
            can_allow = false;
            problem.get_or_insert_with(|| "This account has no project it can give access to. Create one in Memoryx, or use another account.".into());
        }
    }
    let account = match &who {
        Some(identity) => format!(
            "<p>Signed in as <strong>{}</strong>. <button class=\"link\" type=\"submit\" name=\"decision\" value=\"switch\" formnovalidate>Use another account</button></p>",
            escape(&identity.user.email)
        ),
        None => "<label for=\"email\">Email</label><input id=\"email\" name=\"email\" type=\"email\" autocomplete=\"username\" required>\
                 <label for=\"password\">Password</label><input id=\"password\" name=\"password\" type=\"password\" autocomplete=\"current-password\" required>"
            .to_string(),
    };
    // An app's permissions are shown once we know whose projects to offer.
    let first_sign_in = app && who.is_none();
    let what = if first_sign_in { format!("<p>Sign in to Memoryx to choose what <strong>{name}</strong> may use.</p>") } else if can_allow { consent(&req, &projects, get(pairs, "project")) } else { String::new() };
    let problem = problem.map(|p| format!("<p class=\"bad\">{}</p>", escape(&p))).unwrap_or_default();
    let go = match (first_sign_in, can_allow) {
        (true, _) => "<button class=\"primary\" type=\"submit\" name=\"decision\" value=\"allow\">Sign in</button>",
        (_, true) => "<button class=\"primary\" type=\"submit\" name=\"decision\" value=\"allow\">Allow</button>",
        _ => "",
    };
    // Enter presses a form's first button, so Cancel comes after it (the row is shown reversed).
    let inner = format!(
        "<h1>Connect {name} to Memoryx</h1>{problem}<form method=\"post\" action=\"/oauth/authorize\">{hidden}{what}{account}\
         <div class=\"row\">{go}<button type=\"submit\" name=\"decision\" value=\"deny\" formnovalidate>Cancel</button></div></form>"
    );
    html(200, page("Connect to Memoryx", &inner), &req.redirect_uri)
}

fn with_params(uri: &str, params: &[(&str, &str)]) -> String {
    let mut url = match reqwest::Url::parse(uri) {
        Ok(url) => url,
        Err(_) => return uri.to_string(),
    };
    {
        let mut q = url.query_pairs_mut();
        for (k, v) in params {
            if !v.is_empty() {
                q.append_pair(k, v);
            }
        }
    }
    url.to_string()
}

fn redirect(to: &str, extra: Vec<Header>) -> Reply {
    let mut headers = vec![Header::from_bytes("Location", to).unwrap(), Header::from_bytes("Cache-Control", "no-store").unwrap()];
    headers.extend(extra);
    reply(302, Vec::new(), "text/plain", headers)
}

fn authorize_submit(ctx: &Ctx, body: &[u8]) -> Reply {
    if !ctx.same_origin() {
        return error(403, "Cross-site request refused");
    }
    let pairs = form(&String::from_utf8_lossy(body));
    let req = match check_request(&pairs) {
        Ok(req) => req,
        Err(e) => return html(400, page("Cannot connect", &format!("<h1>Cannot connect</h1><p class=\"bad\">{}</p>", escape(&e))), ""),
    };
    match get(&pairs, "decision") {
        "allow" => {}
        "switch" => return authorize_page(ctx, &pairs, Viewer::Other, None),
        _ => return redirect(&with_params(&req.redirect_uri, &[("error", "access_denied"), ("state", &req.state)]), vec![]),
    }
    let mut cookie = Vec::new();
    // A filled-in form wins over the browser's session: it is how another account is used.
    let identity = match if get(&pairs, "email").is_empty() { signed_in(ctx) } else { None } {
        Some(identity) => identity,
        None => match block_on(auth::login(get(&pairs, "email"), get(&pairs, "password"))) {
            Ok(Some(token)) => match block_on(auth::session_identity(&token)) {
                Ok(Some(identity)) => {
                    cookie.push(session_cookie(ctx, &token, 14 * 24 * 3600));
                    identity
                }
                _ => return authorize_page(ctx, &pairs, Viewer::Other, Some("Could not sign in")),
            },
            Ok(None) => return authorize_page(ctx, &pairs, Viewer::Other, Some("Wrong email or password")),
            Err(e) => return authorize_page(ctx, &pairs, Viewer::Other, Some(&e)),
        },
    };
    let user_id = identity.user.id.clone();
    let mut project = String::new();
    if req.access != Access::Person {
        project = get(&pairs, "project").to_string();
        let allowed = projects_for(&identity, req.access.writes()).is_ok_and(|all| all.iter().any(|(id, _)| *id == project));
        if !allowed {
            // Just signed in (nothing chosen yet), or not a project this person can give.
            let problem = (!project.is_empty()).then_some("Pick one of your projects.");
            let mut page = authorize_page(ctx, &pairs, Viewer::Now(identity), problem);
            cookie.into_iter().for_each(|c| page.add_header(c));
            return page;
        }
    }
    let code = format!("mcc_{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    let saved = block_on(async {
        let client = client().await?;
        client
            .execute(
                &format!(
                    "INSERT INTO llmwiki_oauth_codes (code_hash, client_id, user_id, redirect_uri, challenge, scope, project_id, expires_at) \
                     VALUES ($1,$2,$3,$4,$5,$6,$7, now() + interval '{CODE_MINUTES} minutes')"
                ),
                &[&tenancy::hash_key(&code), &req.client_id, &user_id, &req.redirect_uri, &req.challenge, &req.scope, &project],
            )
            .await
            .map_err(|e| format!("authorize: {e}"))
    });
    if let Err(e) = saved {
        return authorize_page(ctx, &pairs, Viewer::Session, Some(&e));
    }
    redirect(&with_params(&req.redirect_uri, &[("code", &code), ("state", &req.state)]), cookie)
}

fn token(body: &[u8]) -> Reply {
    let raw = String::from_utf8_lossy(body).to_string();
    // Form-encoded per the spec; JSON is accepted too.
    let pairs: Vec<(String, String)> = match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Object(map)) => map.into_iter().map(|(k, v)| (k, v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()))).collect(),
        _ => form(&raw),
    };
    if get(&pairs, "grant_type") != "authorization_code" {
        return oauth_error(400, "unsupported_grant_type", "Only authorization_code is supported");
    }
    let code = get(&pairs, "code").to_string();
    let verifier = get(&pairs, "code_verifier").to_string();
    let result: Result<Result<Value, (&str, &str)>, String> = block_on(async {
        let client = client().await?;
        // One use only: the code is deleted as it is read.
        let row = client
            .query_opt(
                "DELETE FROM llmwiki_oauth_codes WHERE code_hash = $1 RETURNING client_id, user_id, redirect_uri, challenge, expires_at > now(), scope, project_id",
                &[&tenancy::hash_key(&code)],
            )
            .await
            .map_err(|e| format!("token: {e}"))?;
        let Some(row) = row else { return Ok(Err(("invalid_grant", "Unknown or used code"))) };
        let (client_id, user_id, redirect_uri, challenge, fresh): (String, String, String, String, bool) =
            (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4));
        let access = access_for(row.get(5))?;
        let project: String = row.get(6);
        if !fresh {
            return Ok(Err(("invalid_grant", "The code expired")));
        }
        let asked_client = get(&pairs, "client_id");
        if !asked_client.is_empty() && asked_client != client_id {
            return Ok(Err(("invalid_grant", "The code was issued to another client")));
        }
        let asked_redirect = get(&pairs, "redirect_uri");
        if !asked_redirect.is_empty() && asked_redirect != redirect_uri {
            return Ok(Err(("invalid_grant", "redirect_uri does not match")));
        }
        if !pkce_ok(&verifier, &challenge) {
            return Ok(Err(("invalid_grant", "code_verifier does not match the code_challenge")));
        }
        let name: String = client
            .query_opt("SELECT name FROM llmwiki_oauth_clients WHERE id = $1", &[&client_id])
            .await
            .map_err(|e| format!("token: {e}"))?
            .map(|r| r.get(0))
            .unwrap_or_default();
        let mut options = tenancy::KeyOptions { label: format!("Connected app: {name}"), ..Default::default() };
        if let Access::App { users, scopes } = &access {
            if project.is_empty() {
                return Ok(Err(("invalid_grant", "No project was chosen")));
            }
            options.kind = if *users { "service".into() } else { "personal".into() };
            options.scopes = Some(scopes.clone());
            options.project_ids = vec![project.clone()];
        }
        let options = options.validated()?;
        let issued = tenancy::issue_api_key_with(&user_id, &options).await?;
        // Signing in again from the same client replaces its key.
        let old: Option<String> = client
            .query_opt("SELECT key_id FROM llmwiki_oauth_grants WHERE user_id = $1 AND client_id = $2", &[&user_id, &client_id])
            .await
            .map_err(|e| format!("token: {e}"))?
            .map(|r| r.get(0));
        client
            .execute(
                "INSERT INTO llmwiki_oauth_grants (user_id, client_id, key_id) VALUES ($1, $2, $3) \
                 ON CONFLICT (user_id, client_id) DO UPDATE SET key_id = EXCLUDED.key_id, created_at = now()",
                &[&user_id, &client_id, &issued.id],
            )
            .await
            .map_err(|e| format!("token: {e}"))?;
        if let Some(old) = old {
            let _ = tenancy::revoke_own_api_key(&user_id, &old).await;
        }
        let mut out = json!({ "access_token": issued.key, "token_type": "Bearer", "scope": access.granted() });
        if !project.is_empty() {
            out["project_id"] = json!(project);
        }
        Ok(Ok(out))
    });
    match result {
        Ok(Ok(out)) => json_reply(200, out),
        Ok(Err((code, description))) => oauth_error(400, code, description),
        Err(e) => oauth_error(503, "server_error", &e),
    }
}

/// `POST /oauth/revoke` {token}: a client gives its token back. Only tokens
/// this flow issued are revoked, so a key someone made by hand is never lost
/// this way. Always 200, whether or not the token was one (RFC 7009).
fn revoke(body: &[u8]) -> Reply {
    let pairs = form(&String::from_utf8_lossy(body));
    let token = get(&pairs, "token");
    if token.is_empty() {
        return oauth_error(400, "invalid_request", "token is required");
    }
    let done = block_on(async {
        let client = client().await?;
        let row = client
            .query_opt(
                "DELETE FROM llmwiki_oauth_grants g USING llmwiki_api_keys k WHERE k.id = g.key_id AND k.key_hash = $1 RETURNING g.user_id, g.key_id",
                &[&tenancy::hash_key(token)],
            )
            .await
            .map_err(|e| format!("revoke: {e}"))?;
        if let Some(row) = row {
            tenancy::revoke_own_api_key(row.get(0), row.get(1)).await?;
        }
        Ok::<_, String>(())
    });
    match done {
        Ok(()) => json_reply(200, json!({})),
        Err(e) => oauth_error(503, "server_error", &e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn body_of(reply: Reply) -> (u16, Value) {
        let status = reply.status_code().0;
        let mut text = String::new();
        let _ = reply.into_reader().read_to_string(&mut text);
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    #[test]
    #[ignore]
    fn code_becomes_a_revocable_key_once_against_postgres() {
        use crate::commands::source_index::{set_active_config, SourceIndexConfig};
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else { return };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let tag = uuid::Uuid::new_v4().simple().to_string();
        let (org, user) = (format!("org_{tag}"), format!("usr_{tag}"));
        block_on(async {
            let c = client().await.unwrap();
            tenancy::authenticate("lwk_warmup").await.ok(); // tenancy schema
            c.execute("INSERT INTO llmwiki_orgs (id, name) VALUES ($1, 'T')", &[&org]).await.unwrap();
            c.execute("INSERT INTO llmwiki_users (id, org_id, email) VALUES ($1, $2, $3)", &[&user, &org, &format!("{tag}@x")]).await.unwrap();
        });
        let (status, reg) = body_of(register(serde_json::to_vec(&json!({ "client_name": "Test app", "redirect_uris": ["http://localhost:9/cb"] })).unwrap().as_slice()));
        assert_eq!(status, 201, "{reg}");
        let client_id = reg["client_id"].as_str().unwrap().to_string();
        assert_eq!(body_of(register(br#"{"redirect_uris":["http://evil.example/cb"]}"#)).0, 400);
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let grant = |code: &str| {
            block_on(async {
                client().await.unwrap().execute(
                    "INSERT INTO llmwiki_oauth_codes (code_hash, client_id, user_id, redirect_uri, challenge, expires_at) VALUES ($1,$2,$3,'http://localhost:9/cb',$4, now() + interval '5 minutes')",
                    &[&tenancy::hash_key(code), &client_id, &user, &"E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"],
                ).await.unwrap();
            })
        };
        let exchange = |code: &str, verifier: &str| {
            body_of(token(format!("grant_type=authorization_code&code={code}&code_verifier={verifier}&client_id={client_id}&redirect_uri=http%3A%2F%2Flocalhost%3A9%2Fcb").as_bytes()))
        };
        grant("code-1");
        assert_eq!(exchange("code-1", "wrong-verifier-wrong-verifier-wrong-verifier-x").1["error"], "invalid_grant", "PKCE checked");
        grant("code-2");
        let (status, first) = exchange("code-2", verifier);
        assert_eq!(status, 200, "{first}");
        let key1 = first["access_token"].as_str().unwrap().to_string();
        assert!(key1.starts_with(tenancy::KEY_PREFIX));
        assert_eq!(block_on(tenancy::authenticate(&key1)).unwrap().map(|i| i.user.id), Some(user.clone()), "the token is the person's key");
        assert_eq!(exchange("code-2", verifier).1["error"], "invalid_grant", "a code works once");
        grant("code-3");
        let key2 = exchange("code-3", verifier).1["access_token"].as_str().unwrap().to_string();
        assert!(block_on(tenancy::authenticate(&key1)).unwrap().is_none(), "signing in again replaces the client's old key");
        assert!(block_on(tenancy::authenticate(&key2)).unwrap().is_some());
        // An application: one project, chosen permissions, its own users kept apart.
        let ws = format!("ws_{tag}");
        block_on(async {
            client().await.unwrap().execute(
                "INSERT INTO llmwiki_oauth_codes (code_hash, client_id, user_id, redirect_uri, challenge, scope, project_id, expires_at) \
                 VALUES ($1,$2,$3,'http://localhost:9/cb',$4,'users memory:read memory:write',$5, now() + interval '5 minutes')",
                &[&tenancy::hash_key("code-4"), &client_id, &user, &"E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM", &ws],
            ).await.unwrap();
        });
        let (status, app) = exchange("code-4", verifier);
        assert_eq!((status, app["project_id"].as_str(), app["scope"].as_str()), (200, Some(ws.as_str()), Some("users memory:read memory:write")), "{app}");
        let app_key = app["access_token"].as_str().unwrap().to_string();
        let grant_of = |key: &str| block_on(tenancy::authenticate(key)).unwrap().and_then(|i| i.key);
        let key = grant_of(&app_key).unwrap();
        assert_eq!((key.kind.as_str(), key.project_ids, key.scopes.map(|s| s.len())), ("service", vec![ws], Some(2)));
        // Giving a token back ends it; a key made by hand is not touched.
        let by_hand = block_on(tenancy::issue_api_key_with(&user, &tenancy::KeyOptions::default())).unwrap().key;
        for key in [&app_key, &by_hand, &"lwk_unknown".to_string()] {
            assert_eq!(body_of(revoke(format!("token={key}").as_bytes())).0, 200);
        }
        assert!(grant_of(&app_key).is_none());
        assert!(grant_of(&by_hand).is_some());
        block_on(async {
            let c = client().await.unwrap();
            c.execute("DELETE FROM llmwiki_oauth_grants WHERE user_id = $1", &[&user]).await.unwrap();
            c.execute("DELETE FROM llmwiki_oauth_clients WHERE id = $1", &[&client_id]).await.unwrap();
            c.execute("DELETE FROM llmwiki_orgs WHERE id = $1", &[&org]).await.unwrap();
        });
    }

    #[test]
    fn what_a_scope_asks_for() {
        for person in ["", "memory wiki", "mcp:connect", "memory wiki users memory:read memory:write knowledge:read knowledge:write"] {
            assert_eq!(access_for(person), Ok(Access::Person), "{person}");
        }
        let app = access_for("knowledge:read users memory:read").unwrap();
        assert_eq!(app, Access::App { users: true, scopes: vec!["memory:read".into(), "knowledge:read".into()] });
        assert_eq!(app.granted(), "users memory:read knowledge:read");
        assert!(!app.writes() && access_for("memory:write").unwrap().writes());
        assert!(access_for("users").is_err(), "for its users, but to do nothing");
    }

    #[test]
    fn the_form_may_lead_back_to_the_client_only() {
        assert_eq!(form_target("https://app.example/cb?x=1"), "https://app.example");
        assert_eq!(form_target("http://localhost:6274/cb"), "http://localhost:6274");
        assert_eq!(form_target("cursor://anysphere/cb"), "cursor:");
    }

    #[test]
    fn pkce_s256() {
        // RFC 7636 appendix B.
        assert!(pkce_ok("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk", "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"));
        assert!(!pkce_ok("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXX", "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"));
        assert!(!pkce_ok("short", "anything"));
    }

    #[test]
    fn redirect_uris() {
        for ok in ["https://chatgpt.com/connector_platform_oauth_redirect", "http://localhost:6274/oauth/callback", "http://127.0.0.1:33418/cb", "cursor://anysphere.cursor-mcp/oauth/callback"] {
            assert!(redirect_allowed(ok), "{ok}");
        }
        for bad in ["http://evil.example/cb", "javascript:alert(1)", "data:text/html,x", "https://x.example/cb#frag", "not a url"] {
            assert!(!redirect_allowed(bad), "{bad}");
        }
    }

    #[test]
    fn metadata_points_at_this_server() {
        let pr = protected_resource("https://m.example");
        assert_eq!(pr["resource"], "https://m.example/mcp");
        assert_eq!(pr["authorization_servers"][0], "https://m.example");
        let md = server_metadata("https://m.example");
        assert_eq!(md["token_endpoint"], "https://m.example/oauth/token");
        assert_eq!(md["code_challenge_methods_supported"][0], "S256");
        assert_eq!(form("a=1&redirect_uri=https%3A%2F%2Fx%2Fcb&b=two+words"), vec![
            ("a".to_string(), "1".to_string()), ("redirect_uri".to_string(), "https://x/cb".to_string()), ("b".to_string(), "two words".to_string()),
        ]);
        assert_eq!(with_params("https://x.example/cb?k=1", &[("code", "c d"), ("state", "")]), "https://x.example/cb?k=1&code=c+d");
        assert!(escape("<a href='x'>").starts_with("&lt;a href=&#39;x&#39;&gt;"));
    }
}
