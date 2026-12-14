//! Webhooks: memory changes pushed to an agent's or product's own endpoint.
//!
//! - **What is sent.** Every change in a project's memory history (added,
//!   replaced, updated, approved, shared, deleted, …) as `memory.<event>`,
//!   batched: one signed `POST` carries up to 100 changes, oldest first.
//! - **Who sees what.** A webhook belongs to the person who made it (with a
//!   key or in the web app) and gets only what that person could read:
//!   their own memories, their service keys' end users' memories, and the
//!   project's shared memories. Their access is checked again before each
//!   delivery; a webhook whose owner lost access is turned off.
//! - **Delivery.** A loop on every server instance claims due webhooks
//!   (`FOR UPDATE SKIP LOCKED`, so instances never send the same batch). A
//!   2xx answer moves the webhook's cursor; anything else is retried with
//!   backoff (10 s doubling to 1 h) and the webhook is turned off after 15
//!   failures in a row. Changes are never lost while it is off: turning it on
//!   again resumes from the cursor.
//! - **Signature.** `X-Memoryx-Signature: t=<unix seconds>,v1=<hex HMAC-SHA256
//!   of "<t>.<body>" with the webhook's secret>`. Receivers check it and
//!   reject old timestamps (the SDKs' `verify_webhook`).
//! - **Safety.** HTTPS only, no redirects, and addresses that resolve to
//!   private, loopback or link-local networks are refused (checked at every
//!   delivery, and the request goes to the address that was checked).
//!   `LLM_WIKI_WEBHOOK_ALLOW_PRIVATE=1` allows `http://` and private addresses,
//!   for local development only.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_postgres::Client;

use crate::commands::source_index::active_client;
use crate::commands::tenancy::Identity;

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS llmwiki_webhooks (
    id              text        PRIMARY KEY,
    user_id         text        NOT NULL,
    org_id          text        NOT NULL,
    key_id          text,
    project_id      text        NOT NULL,
    project_key     text        NOT NULL,
    url             text        NOT NULL,
    secret          text        NOT NULL,
    events          text[]      NOT NULL DEFAULT '{}',
    description     text        NOT NULL DEFAULT '',
    cursor          bigint      NOT NULL DEFAULT 0,
    active          boolean     NOT NULL DEFAULT true,
    failures        integer     NOT NULL DEFAULT 0,
    next_attempt_at timestamptz NOT NULL DEFAULT now(),
    last_status     integer,
    last_error      text,
    last_delivery_at timestamptz,
    created_at      timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS llmwiki_webhooks_due ON llmwiki_webhooks (next_attempt_at) WHERE active;
CREATE INDEX IF NOT EXISTS llmwiki_webhooks_user ON llmwiki_webhooks (user_id);
"#;

/// Event types a webhook may ask for (empty list: all).
pub const EVENT_TYPES: &[&str] = &[
    "memory.added",
    "memory.proposed",
    "memory.confirmed",
    "memory.approved",
    "memory.replaced",
    "memory.updated",
    "memory.shared",
    "memory.promoted",
    "memory.merged",
    "memory.deleted",
    "memory.deleted_all",
];

/// Changes per delivery.
const BATCH: i64 = 100;
/// Failures in a row before a webhook is turned off.
const MAX_FAILURES: i32 = 15;
const MAX_PER_USER: i64 = 25;

async fn ensure_schema(client: &Client) -> Result<(), String> {
    crate::commands::source_index::ensure_once(client, "webhooks", SCHEMA_SQL).await.map_err(|e| format!("webhooks schema: {e}"))
}

fn allow_private() -> bool {
    std::env::var("LLM_WIKI_WEBHOOK_ALLOW_PRIVATE").is_ok_and(|v| matches!(v.trim(), "1" | "true" | "yes"))
}

fn event_type(event: &str) -> String {
    format!("memory.{}", match event {
        "ADD" => "added",
        "PROPOSE" => "proposed",
        "CONFIRM" => "confirmed",
        "APPROVE" => "approved",
        "REPLACE" => "replaced",
        "UPDATE" => "updated",
        "SHARE" => "shared",
        "PROMOTE" => "promoted",
        "MERGE" => "merged",
        "DELETE" => "deleted",
        "DELETE_ALL" => "deleted_all",
        other => return format!("memory.{}", other.to_ascii_lowercase()),
    })
}

// ── Address checks ──────────────────────────────────────────────────────

/// Addresses a webhook may never reach: loopback, private, link-local,
/// carrier-grade NAT, multicast, documentation and unspecified ranges.
pub(crate) fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || a == 0
                || (a == 100 && (64..128).contains(&b))
                || (a == 192 && b == 0)
                || a >= 240
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_blocked_ip(IpAddr::V4(v4));
            }
            let first = v6.segments()[0];
            v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
        }
    }
}

/// The URL, and the addresses it may be sent to; `Err` explains a refusal.
pub(crate) async fn check_url(raw: &str) -> Result<(reqwest::Url, Vec<SocketAddr>), String> {
    let url = reqwest::Url::parse(raw.trim()).map_err(|e| format!("Invalid URL: {e}"))?;
    let private_ok = allow_private();
    match url.scheme() {
        "https" => {}
        "http" if private_ok => {}
        _ => return Err("Webhook URLs must use https://".into()),
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("Put credentials in the signature check, not the URL".into());
    }
    let host = url.host_str().ok_or("The URL has no host")?.trim_matches(['[', ']']).to_string();
    let port = url.port_or_known_default().unwrap_or(443);
    let addrs: Vec<SocketAddr> = tokio::time::timeout(Duration::from_secs(5), tokio::net::lookup_host((host.as_str(), port)))
        .await
        .map_err(|_| format!("Could not resolve {host}"))?
        .map_err(|e| format!("Could not resolve {host}: {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("{host} has no address"));
    }
    if !private_ok {
        if let Some(bad) = addrs.iter().find(|a| is_blocked_ip(a.ip())) {
            return Err(format!("{host} resolves to a private or reserved address ({})", bad.ip()));
        }
    }
    Ok((url, addrs))
}

// ── Signing ─────────────────────────────────────────────────────────────

pub(crate) fn signature(secret: &str, timestamp: i64, body: &[u8]) -> String {
    let mut message = format!("{timestamp}.").into_bytes();
    message.extend_from_slice(body);
    let mac = super::storage::hmac_sha256(secret.as_bytes(), &message);
    format!("t={timestamp},v1={}", mac.iter().map(|b| format!("{b:02x}")).collect::<String>())
}

// ── Management ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WebhookInput {
    pub url: String,
    /// A project id or path, or `org` for organisation memory.
    pub project_id: String,
    pub events: Vec<String>,
    pub description: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Webhook {
    pub id: String,
    pub url: String,
    pub project_id: String,
    pub events: Vec<String>,
    pub description: String,
    pub active: bool,
    pub failures: i32,
    pub last_status: Option<i32>,
    pub last_error: Option<String>,
    pub last_delivery_at: Option<String>,
    pub created_at: String,
}

const COLUMNS: &str = "id, url, project_id, events, description, active, failures, last_status, last_error, last_delivery_at::text, created_at::text";

fn from_row(r: &tokio_postgres::Row) -> Webhook {
    Webhook {
        id: r.get(0),
        url: r.get(1),
        project_id: r.get(2),
        events: r.get(3),
        description: r.get(4),
        active: r.get(5),
        failures: r.get(6),
        last_status: r.get(7),
        last_error: r.get(8),
        last_delivery_at: r.get(9),
        created_at: r.get(10),
    }
}

/// A new webhook for `identity` on `project_key` (already resolved and
/// readable by the caller). Returns it with its secret (shown once).
pub async fn create(identity: &Identity, project_id: &str, project_key: &str, input: &WebhookInput) -> Result<(Webhook, String), String> {
    let mut events: Vec<String> = input.events.iter().map(|e| e.trim().to_string()).filter(|e| !e.is_empty()).collect();
    events.sort();
    events.dedup();
    if let Some(bad) = events.iter().find(|e| !EVENT_TYPES.contains(&e.as_str())) {
        return Err(format!("Unknown event '{bad}' (use {})", EVENT_TYPES.join(", ")));
    }
    check_url(&input.url).await?;
    let client = active_client().await?;
    ensure_schema(&client).await?;
    crate::commands::memory::ensure_schema(&client).await?;
    let count: i64 = client
        .query_one("SELECT count(*) FROM llmwiki_webhooks WHERE user_id = $1", &[&identity.user.id])
        .await
        .map_err(|e| format!("webhooks: {e}"))?
        .get(0);
    if count >= MAX_PER_USER {
        return Err(format!("At most {MAX_PER_USER} webhooks per person"));
    }
    let id = format!("wh_{}", uuid::Uuid::new_v4().simple());
    let secret = format!("whsec_{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    let key_id = identity.key.as_ref().map(|k| k.id.clone());
    let description: String = input.description.trim().chars().take(200).collect();
    // Only changes made from now on.
    let row = client
        .query_one(
            &format!(
                "INSERT INTO llmwiki_webhooks (id, user_id, org_id, key_id, project_id, project_key, url, secret, events, description, cursor) \
                 VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10, COALESCE((SELECT max(id) FROM llmwiki_memory_history), 0)) RETURNING {COLUMNS}"
            ),
            &[&id, &identity.user.id, &identity.org.id, &key_id, &project_id, &project_key, &input.url.trim(), &secret, &events, &description],
        )
        .await
        .map_err(|e| format!("create webhook: {e}"))?;
    Ok((from_row(&row), secret))
}

pub async fn list(user_id: &str) -> Result<Vec<Webhook>, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let rows = client
        .query(&format!("SELECT {COLUMNS} FROM llmwiki_webhooks WHERE user_id = $1 ORDER BY created_at DESC"), &[&user_id])
        .await
        .map_err(|e| format!("list webhooks: {e}"))?;
    Ok(rows.iter().map(from_row).collect())
}

pub async fn delete(user_id: &str, id: &str) -> Result<bool, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let n = client
        .execute("DELETE FROM llmwiki_webhooks WHERE id = $1 AND user_id = $2", &[&id, &user_id])
        .await
        .map_err(|e| format!("delete webhook: {e}"))?;
    Ok(n > 0)
}

/// Turn a webhook on (resetting its failures) or off.
pub async fn set_active(user_id: &str, id: &str, active: bool) -> Result<Option<Webhook>, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let row = client
        .query_opt(
            &format!(
                "UPDATE llmwiki_webhooks SET active = $3, failures = 0, next_attempt_at = now(), \
                 last_error = CASE WHEN $3 THEN NULL ELSE last_error END WHERE id = $1 AND user_id = $2 RETURNING {COLUMNS}"
            ),
            &[&id, &user_id, &active],
        )
        .await
        .map_err(|e| format!("update webhook: {e}"))?;
    Ok(row.as_ref().map(from_row))
}

/// Send a `ping` to one of the person's webhooks now; the receiver's status.
pub async fn ping(user_id: &str, id: &str) -> Result<Option<Value>, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let Some(row) = client
        .query_opt("SELECT url, secret, project_id FROM llmwiki_webhooks WHERE id = $1 AND user_id = $2", &[&id, &user_id])
        .await
        .map_err(|e| format!("webhook: {e}"))?
    else {
        return Ok(None);
    };
    let (url, secret, project_id): (String, String, String) = (row.get(0), row.get(1), row.get(2));
    let body = json!({ "webhookId": id, "projectId": project_id, "type": "ping", "events": [] });
    Ok(Some(match post(&url, &secret, id, &body).await {
        Ok(status) => json!({ "ok": (200..300).contains(&status), "status": status }),
        Err(e) => json!({ "ok": false, "error": e }),
    }))
}

/// One signed POST; the HTTP status, or why it could not be sent.
async fn post(url: &str, secret: &str, webhook_id: &str, body: &Value) -> Result<u16, String> {
    let (url, addrs) = check_url(url).await?;
    let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']).to_string();
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .connect_timeout(Duration::from_secs(5))
        .resolve_to_addrs(&host, &addrs)
        .user_agent(concat!("memoryx-webhooks/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| e.to_string())?;
    let bytes = serde_json::to_vec(body).map_err(|e| e.to_string())?;
    let timestamp = chrono::Utc::now().timestamp();
    let response = client
        .post(url)
        .header("content-type", "application/json")
        .header("x-memoryx-webhook", webhook_id)
        .header("x-memoryx-signature", signature(secret, timestamp, &bytes))
        .body(bytes)
        .send()
        .await
        .map_err(|e| format!("delivery failed: {e}"))?;
    Ok(response.status().as_u16())
}

// ── Delivery ────────────────────────────────────────────────────────────

struct Due {
    id: String,
    user_id: String,
    project_id: String,
    project_key: String,
    url: String,
    secret: String,
    events: Vec<String>,
    cursor: i64,
    failures: i32,
}

/// Whether the owner may still read the webhook's memory store.
async fn owner_can_read(due: &Due) -> Result<bool, String> {
    let Some(mut identity) = crate::commands::tenancy::identity_for_user(&due.user_id).await? else { return Ok(false) };
    if due.project_key.starts_with("org:") {
        return Ok(crate::commands::memory_org::store_key(&identity.org.id) == due.project_key);
    }
    identity.workspaces.extend(crate::commands::projects::access_entries(&identity).await?);
    Ok(identity
        .workspaces
        .iter()
        .any(|w| crate::commands::source_index::project_key(&w.workspace.project_path) == due.project_key))
}

/// The changes after the cursor that this webhook's owner may see, and the
/// new cursor (past changes it may not see, too).
async fn pending(client: &Client, due: &Due) -> Result<(Vec<Value>, i64), String> {
    let rows = client
        .query(
            "SELECT h.id, h.memory_id, h.event, h.at::text, h.actor, h.user_id, h.visibility, \
               m.agent_id, m.run_id, m.kind, COALESCE(h.new_content, m.content), m.status \
             FROM llmwiki_memory_history h LEFT JOIN llmwiki_memories m ON m.id = h.memory_id AND h.memory_id <> 0 \
             WHERE h.project_key = $1 AND h.id > $2 ORDER BY h.id LIMIT $3",
            &[&due.project_key, &due.cursor, &BATCH],
        )
        .await
        .map_err(|e| format!("webhook feed: {e}"))?;
    let mut cursor = due.cursor;
    let mut out = Vec::new();
    let end_user_prefix = format!("eu:{}:", due.user_id);
    let org_store = due.project_key.starts_with("org:");
    for r in &rows {
        cursor = r.get(0);
        let owner: Option<String> = r.get(5);
        let visibility: Option<String> = r.get(6);
        let owner = owner.unwrap_or_default();
        let mine = owner == due.user_id;
        let end_user = owner.strip_prefix(&end_user_prefix);
        let shared = match visibility.as_deref() {
            Some("shared") => !org_store,
            Some("org") => org_store,
            _ => false,
        };
        if !(mine || end_user.is_some() || shared) {
            continue;
        }
        let kind = event_type(r.get::<_, &str>(2));
        if !due.events.is_empty() && !due.events.contains(&kind) {
            continue;
        }
        let memory_id: i64 = r.get(1);
        out.push(json!({
            "id": format!("evt_{}", r.get::<_, i64>(0)),
            "type": kind,
            "createdAt": r.get::<_, String>(3),
            "memoryId": (memory_id != 0).then_some(memory_id),
            "actor": r.get::<_, String>(4),
            "userId": end_user.map(str::to_string).unwrap_or(owner.clone()),
            "endUser": end_user.is_some(),
            "visibility": visibility,
            "agentId": r.get::<_, Option<String>>(7),
            "runId": r.get::<_, Option<String>>(8),
            "kind": r.get::<_, Option<String>>(9),
            "content": r.get::<_, Option<String>>(10),
            "status": r.get::<_, Option<String>>(11),
        }));
    }
    Ok((out, cursor))
}

async fn deliver(client: &Client, due: Due) -> Result<(), String> {
    let (events, cursor) = pending(client, &due).await?;
    let mut outcome: Result<Option<u16>, String> = Ok(None);
    if !events.is_empty() {
        if !owner_can_read(&due).await? {
            client
                .execute(
                    "UPDATE llmwiki_webhooks SET active = false, last_error = 'The owner can no longer open this project' WHERE id = $1",
                    &[&due.id],
                )
                .await
                .map_err(|e| e.to_string())?;
            return Ok(());
        }
        let body = json!({
            "webhookId": due.id,
            "deliveryId": format!("dlv_{}", uuid::Uuid::new_v4().simple()),
            "projectId": due.project_id,
            "type": "memory.changes",
            "events": events,
        });
        outcome = match post(&due.url, &due.secret, &due.id, &body).await {
            Ok(status) if (200..300).contains(&status) => Ok(Some(status)),
            Ok(status) => Err(format!("HTTP {status}")),
            Err(e) => Err(e),
        };
    }
    match outcome {
        Ok(status) => {
            let status = status.map(i32::from);
            client
                .execute(
                    "UPDATE llmwiki_webhooks SET cursor = GREATEST(cursor, $2), failures = 0, next_attempt_at = now(), last_error = NULL, \
                     last_status = COALESCE($3, last_status), last_delivery_at = CASE WHEN $3 IS NULL THEN last_delivery_at ELSE now() END WHERE id = $1",
                    &[&due.id, &cursor, &status],
                )
                .await
                .map_err(|e| e.to_string())?;
        }
        Err(error) => {
            let failures = due.failures + 1;
            let wait = (10i64 << failures.min(9)).min(3600) as f64;
            let status = error.strip_prefix("HTTP ").and_then(|s| s.parse::<i32>().ok());
            client
                .execute(
                    "UPDATE llmwiki_webhooks SET failures = $2, active = $3, last_error = $4, last_status = COALESCE($5, last_status), \
                     next_attempt_at = now() + make_interval(secs => $6) WHERE id = $1",
                    &[&due.id, &failures, &(failures < MAX_FAILURES), &error, &status, &wait],
                )
                .await
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// Claim the webhooks with new changes that are due, and deliver them.
async fn tick() -> Result<usize, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    crate::commands::memory::ensure_schema(&client).await?;
    // A claim lasts 2 minutes: an instance that dies mid-delivery leaves the
    // webhook to another one after that.
    let rows = client
        .query(
            "UPDATE llmwiki_webhooks w SET next_attempt_at = now() + interval '2 minutes' WHERE w.id IN ( \
               SELECT w2.id FROM llmwiki_webhooks w2 JOIN llmwiki_users u ON u.id = w2.user_id \
               WHERE w2.active AND u.disabled_at IS NULL AND w2.next_attempt_at <= now() \
                 AND EXISTS (SELECT 1 FROM llmwiki_memory_history h WHERE h.project_key = w2.project_key AND h.id > w2.cursor) \
               ORDER BY w2.next_attempt_at LIMIT 25 FOR UPDATE OF w2 SKIP LOCKED) \
             RETURNING id, user_id, project_id, project_key, url, secret, events, cursor, failures",
            &[],
        )
        .await
        .map_err(|e| format!("claim webhooks: {e}"))?;
    let claimed: Vec<Due> = rows
        .iter()
        .map(|r| Due {
            id: r.get(0),
            user_id: r.get(1),
            project_id: r.get(2),
            project_key: r.get(3),
            url: r.get(4),
            secret: r.get(5),
            events: r.get(6),
            cursor: r.get(7),
            failures: r.get(8),
        })
        .collect();
    drop(client);
    let n = claimed.len();
    let tasks: Vec<_> = claimed
        .into_iter()
        .map(|due| {
            tokio::spawn(async move {
                let id = due.id.clone();
                let result = match active_client().await {
                    Ok(client) => deliver(&client, due).await,
                    Err(e) => Err(e),
                };
                if let Err(e) = result {
                    eprintln!("[webhooks] {id}: {e}");
                }
            })
        })
        .collect();
    for task in tasks {
        let _ = task.await;
    }
    Ok(n)
}

/// The delivery loop (every server instance runs one). Off with
/// `LLM_WIKI_WEBHOOKS=off`.
pub(crate) fn start() {
    if std::env::var("LLM_WIKI_WEBHOOKS").is_ok_and(|v| v.trim().eq_ignore_ascii_case("off")) {
        return;
    }
    super::runtime().spawn(async {
        loop {
            match tick().await {
                Ok(n) if n > 0 => continue,
                Ok(_) => {}
                Err(e) if e.contains("not configured") || e.contains("disabled") => {}
                Err(e) => eprintln!("[webhooks] {e}"),
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_and_reserved_addresses_are_blocked() {
        for ip in ["127.0.0.1", "10.1.2.3", "172.16.0.1", "192.168.1.1", "169.254.169.254", "100.64.0.1", "0.0.0.0", "::1", "fd00::1", "fe80::1", "::ffff:10.0.0.1"] {
            assert!(is_blocked_ip(ip.parse().unwrap()), "{ip} should be blocked");
        }
        for ip in ["8.8.8.8", "1.1.1.1", "2606:4700:4700::1111"] {
            assert!(!is_blocked_ip(ip.parse().unwrap()), "{ip} should be allowed");
        }
    }

    #[test]
    fn signatures_are_hmac_sha256_of_timestamp_and_body() {
        // RFC 4231 test case 2 key/data, framed as "<t>.<body>".
        let sig = signature("Jefe", 0, b"what do ya want for nothing?");
        assert!(sig.starts_with("t=0,v1="));
        let mac = crate::server::storage::hmac_sha256(b"Jefe", b"0.what do ya want for nothing?");
        assert_eq!(sig, format!("t=0,v1={}", mac.iter().map(|b| format!("{b:02x}")).collect::<String>()));
        assert_ne!(signature("other", 0, b"x"), signature("Jefe", 0, b"x"));
    }

    #[test]
    fn event_names() {
        assert_eq!(event_type("ADD"), "memory.added");
        assert_eq!(event_type("DELETE_ALL"), "memory.deleted_all");
        assert_eq!(event_type("NEW_THING"), "memory.new_thing");
    }

    #[tokio::test]
    async fn urls_must_be_https_and_public() {
        assert!(check_url("http://example.com/hook").await.unwrap_err().contains("https"));
        assert!(check_url("https://127.0.0.1/hook").await.unwrap_err().contains("private"));
        assert!(check_url("https://user:pw@example.com/").await.is_err());
        assert!(check_url("ftp://example.com/").await.is_err());
    }
}
