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
"#;

const SCOPES: &[&str] = &["memory", "wiki"];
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
        (Method::Get, "/oauth/authorize") => authorize_page(ctx, &form(&ctx.query), None),
        (Method::Post, "/oauth/authorize") => authorize_submit(ctx, body),
        (Method::Post, "/oauth/token") => cors(token(body)),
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
    json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/oauth/authorize"),
        "token_endpoint": format!("{base}/oauth/token"),
        "registration_endpoint": format!("{base}/oauth/register"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
        "scopes_supported": SCOPES,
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
}

/// Check an authorization request; `Err` is a message to show (never a redirect to an unchecked URI).
fn check_request(pairs: &[(String, String)]) -> Result<Request, String> {
    if get(pairs, "response_type") != "code" {
        return Err("response_type must be code".into());
    }
    if get(pairs, "code_challenge").is_empty() || get(pairs, "code_challenge_method") != "S256" {
        return Err("PKCE with code_challenge_method=S256 is required".into());
    }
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
    })
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

fn signed_in(ctx: &Ctx) -> Option<tenancy::Identity> {
    let token = ctx.cookie(auth::SESSION_COOKIE)?;
    block_on(auth::session_identity(&token)).ok().flatten()
}

fn html(status: u16, body: String) -> Reply {
    reply(
        status,
        body.into_bytes(),
        "text/html; charset=utf-8",
        vec![
            Header::from_bytes("Cache-Control", "no-store").unwrap(),
            Header::from_bytes("Content-Security-Policy", "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'").unwrap(),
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
main{{background:var(--card);border:1px solid var(--line);border-radius:12px;padding:24px;max-width:420px;width:100%}}
h1{{font-size:20px;margin:0 0 8px}} p{{color:var(--muted);margin:0 0 16px}} .bad{{color:var(--bad)}}
label{{display:block;font-size:13px;color:var(--muted);margin:10px 0 4px}}
input{{width:100%;box-sizing:border-box;padding:9px 10px;border:1px solid var(--line);border-radius:8px;background:transparent;color:var(--fg);font:inherit}}
.row{{display:flex;gap:8px;margin-top:18px}} button{{flex:1;padding:10px;border-radius:8px;border:1px solid var(--line);background:transparent;color:var(--fg);font:inherit;cursor:pointer}}
button.primary{{background:var(--accent);color:var(--accent-fg);border-color:var(--accent)}}
</style></head><body><main>{inner}</main></body></html>"#
    )
}

fn authorize_page(ctx: &Ctx, pairs: &[(String, String)], problem: Option<&str>) -> Reply {
    let req = match check_request(pairs) {
        Ok(req) => req,
        Err(e) => return html(400, page("Cannot connect", &format!("<h1>Cannot connect</h1><p class=\"bad\">{}</p>", escape(&e)))),
    };
    let who = signed_in(ctx);
    let hidden: String = ["response_type", "client_id", "redirect_uri", "state", "code_challenge", "code_challenge_method", "scope", "resource"]
        .iter()
        .map(|k| format!("<input type=\"hidden\" name=\"{k}\" value=\"{}\">", escape(get(pairs, k))))
        .collect();
    let sign_in = match &who {
        Some(identity) => format!("<p>Signed in as <strong>{}</strong>.</p>", escape(&identity.user.email)),
        None => "<label for=\"email\">Email</label><input id=\"email\" name=\"email\" type=\"email\" autocomplete=\"username\" required>\
                 <label for=\"password\">Password</label><input id=\"password\" name=\"password\" type=\"password\" autocomplete=\"current-password\" required>"
            .to_string(),
    };
    let problem = problem.map(|p| format!("<p class=\"bad\">{}</p>", escape(p))).unwrap_or_default();
    let inner = format!(
        "<h1>Connect {name} to Memoryx</h1><p><strong>{name}</strong> will read and save your memories and use your wikis, as you. \
         You can disconnect it any time under API keys (\"Connected app: {name}\").</p>{problem}\
         <form method=\"post\" action=\"/oauth/authorize\">{hidden}{sign_in}\
         <div class=\"row\"><button type=\"submit\" name=\"decision\" value=\"deny\">Cancel</button>\
         <button class=\"primary\" type=\"submit\" name=\"decision\" value=\"allow\">Allow</button></div></form>",
        name = escape(&req.client_name),
    );
    html(200, page("Connect to Memoryx", &inner))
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
        Err(e) => return html(400, page("Cannot connect", &format!("<h1>Cannot connect</h1><p class=\"bad\">{}</p>", escape(&e)))),
    };
    if get(&pairs, "decision") != "allow" {
        return redirect(&with_params(&req.redirect_uri, &[("error", "access_denied"), ("state", &req.state)]), vec![]);
    }
    let mut cookie = Vec::new();
    let user_id = match signed_in(ctx) {
        Some(identity) => identity.user.id,
        None => match block_on(auth::login(get(&pairs, "email"), get(&pairs, "password"))) {
            Ok(Some(token)) => match block_on(auth::session_identity(&token)) {
                Ok(Some(identity)) => {
                    cookie.push(session_cookie(ctx, &token, 14 * 24 * 3600));
                    identity.user.id
                }
                _ => return authorize_page(ctx, &pairs, Some("Could not sign in")),
            },
            Ok(None) => return authorize_page(ctx, &pairs, Some("Wrong email or password")),
            Err(e) => return authorize_page(ctx, &pairs, Some(&e)),
        },
    };
    let code = format!("mcc_{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    let saved = block_on(async {
        let client = client().await?;
        client
            .execute(
                &format!(
                    "INSERT INTO llmwiki_oauth_codes (code_hash, client_id, user_id, redirect_uri, challenge, scope, expires_at) \
                     VALUES ($1,$2,$3,$4,$5,$6, now() + interval '{CODE_MINUTES} minutes')"
                ),
                &[&tenancy::hash_key(&code), &req.client_id, &user_id, &req.redirect_uri, &req.challenge, &req.scope],
            )
            .await
            .map_err(|e| format!("authorize: {e}"))
    });
    if let Err(e) = saved {
        return authorize_page(ctx, &pairs, Some(&e));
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
    let result: Result<Result<(String, String), (&str, &str)>, String> = block_on(async {
        let client = client().await?;
        // One use only: the code is deleted as it is read.
        let row = client
            .query_opt(
                "DELETE FROM llmwiki_oauth_codes WHERE code_hash = $1 RETURNING client_id, user_id, redirect_uri, challenge, expires_at > now()",
                &[&tenancy::hash_key(&code)],
            )
            .await
            .map_err(|e| format!("token: {e}"))?;
        let Some(row) = row else { return Ok(Err(("invalid_grant", "Unknown or used code"))) };
        let (client_id, user_id, redirect_uri, challenge, fresh): (String, String, String, String, bool) =
            (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4));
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
        let options = tenancy::KeyOptions { label: format!("Connected app: {name}"), ..Default::default() }.validated()?;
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
        Ok(Ok((issued.key, user_id)))
    });
    match result {
        Ok(Ok((key, _))) => json_reply(200, json!({ "access_token": key, "token_type": "Bearer", "scope": SCOPES.join(" ") })),
        Ok(Err((code, description))) => oauth_error(400, code, description),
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
        block_on(async {
            let c = client().await.unwrap();
            c.execute("DELETE FROM llmwiki_oauth_grants WHERE user_id = $1", &[&user]).await.unwrap();
            c.execute("DELETE FROM llmwiki_oauth_clients WHERE id = $1", &[&client_id]).await.unwrap();
            c.execute("DELETE FROM llmwiki_orgs WHERE id = $1", &[&org]).await.unwrap();
        });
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
