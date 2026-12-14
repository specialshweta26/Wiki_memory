//! Durable project files for the hosted server (phase 3).
//!
//! Every instance keeps a working copy of projects on its own disk. The
//! durable copy lives in an object store (Cloud Storage in production, a
//! local folder in development), content-addressed by SHA-256, and a Postgres
//! manifest records each file's current version and its full history.
//!
//! - Writes: after a command changes files, the instance uploads them and
//!   records a new version (`sync_up`).
//! - Reads: before serving a project, the instance pulls whatever other
//!   instances changed since it last looked (`pull`).
//!
//! Only content people create is durable: raw sources, wiki pages, figures,
//! schema and purpose. Derived data (`.llm-wiki/…` except the project id,
//! `.cache` folders, uploads in progress) is rebuilt locally.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use async_trait_shim::BoxFuture;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::commands::tenancy;

/// Minimal boxed-future helper so the store trait stays object-safe without
/// an extra dependency.
mod async_trait_shim {
    pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;
}

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS llmwiki_file_roots (
    root text   PRIMARY KEY,
    seq  bigint NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS llmwiki_files (
    root       text        NOT NULL,
    path       text        NOT NULL,
    version    integer     NOT NULL,
    seq        bigint      NOT NULL,
    sha256     text,
    size       bigint      NOT NULL DEFAULT 0,
    deleted    boolean     NOT NULL DEFAULT false,
    updated_at timestamptz NOT NULL DEFAULT now(),
    updated_by text        NOT NULL DEFAULT '',
    PRIMARY KEY (root, path)
);
CREATE INDEX IF NOT EXISTS llmwiki_files_seq ON llmwiki_files (root, seq);
CREATE TABLE IF NOT EXISTS llmwiki_file_versions (
    root       text        NOT NULL,
    path       text        NOT NULL,
    version    integer     NOT NULL,
    sha256     text,
    size       bigint      NOT NULL DEFAULT 0,
    deleted    boolean     NOT NULL DEFAULT false,
    created_at timestamptz NOT NULL DEFAULT now(),
    created_by text        NOT NULL DEFAULT '',
    PRIMARY KEY (root, path, version)
);
"#;

// ── Object stores ───────────────────────────────────────────────────────

pub trait ObjectStore: Send + Sync {
    /// Store bytes under `key` unless an object with that key exists.
    fn put<'a>(&'a self, key: &'a str, bytes: Vec<u8>) -> BoxFuture<'a, Result<(), String>>;
    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Vec<u8>, String>>;
    fn describe(&self) -> String;
}

/// A folder standing in for a bucket (development and tests).
pub struct LocalStore {
    pub root: PathBuf,
}

impl ObjectStore for LocalStore {
    fn put<'a>(&'a self, key: &'a str, bytes: Vec<u8>) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let path = self.root.join(key);
            if path.exists() {
                return Ok(());
            }
            let parent = path.parent().ok_or("bad object key")?;
            std::fs::create_dir_all(parent).map_err(|e| format!("object store: {e}"))?;
            let tmp = parent.join(format!(".tmp-{}", uuid::Uuid::new_v4().simple()));
            std::fs::write(&tmp, bytes).map_err(|e| format!("object store: {e}"))?;
            std::fs::rename(&tmp, &path).map_err(|e| format!("object store: {e}"))
        })
    }
    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Vec<u8>, String>> {
        Box::pin(async move { std::fs::read(self.root.join(key)).map_err(|e| format!("object {key}: {e}")) })
    }
    fn describe(&self) -> String {
        format!("folder {}", self.root.display())
    }
}

/// Google Cloud Storage over its JSON API. Access tokens come from the
/// instance metadata server (Compute Engine, Cloud Run) or, for local
/// testing, from `LLM_WIKI_GCS_TOKEN`.
pub struct GcsStore {
    pub bucket: String,
    pub prefix: String,
    token: Mutex<Option<(String, Instant)>>,
}

impl GcsStore {
    pub fn new(bucket: &str, prefix: &str) -> Self {
        Self { bucket: bucket.to_string(), prefix: prefix.trim_matches('/').to_string(), token: Mutex::new(None) }
    }

    fn object_name(&self, key: &str) -> String {
        if self.prefix.is_empty() { key.to_string() } else { format!("{}/{key}", self.prefix) }
    }

    async fn access_token(&self) -> Result<String, String> {
        if let Ok(token) = std::env::var("LLM_WIKI_GCS_TOKEN") {
            if !token.trim().is_empty() {
                return Ok(token.trim().to_string());
            }
        }
        if let Some((token, expires)) = self.token.lock().ok().and_then(|t| t.clone()) {
            if Instant::now() + Duration::from_secs(60) < expires {
                return Ok(token);
            }
        }
        let response = http()
            .get("http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token")
            .header("Metadata-Flavor", "Google")
            .send()
            .await
            .map_err(|e| format!("Cloud Storage credentials unavailable (metadata server): {e}"))?;
        let body: serde_json::Value = response.json().await.map_err(|e| format!("metadata token: {e}"))?;
        let token = body["access_token"].as_str().ok_or("metadata token missing")?.to_string();
        let ttl = body["expires_in"].as_u64().unwrap_or(300);
        if let Ok(mut slot) = self.token.lock() {
            *slot = Some((token.clone(), Instant::now() + Duration::from_secs(ttl)));
        }
        Ok(token)
    }
}

fn http() -> reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            crate::proxy::configure_http_client(reqwest::Client::builder())
                .timeout(Duration::from_secs(300))
                .build()
                .expect("http client")
        })
        .clone()
}

fn url_encode(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

impl ObjectStore for GcsStore {
    fn put<'a>(&'a self, key: &'a str, bytes: Vec<u8>) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let token = self.access_token().await?;
            // ifGenerationMatch=0: create only; content-addressed objects never change.
            let url = format!(
                "https://storage.googleapis.com/upload/storage/v1/b/{}/o?uploadType=media&ifGenerationMatch=0&name={}",
                self.bucket,
                url_encode(&self.object_name(key))
            );
            let response = http()
                .post(url)
                .bearer_auth(token)
                .header("Content-Type", "application/octet-stream")
                .body(bytes)
                .send()
                .await
                .map_err(|e| format!("Cloud Storage upload failed: {e}"))?;
            match response.status().as_u16() {
                200 | 201 | 412 => Ok(()),
                status => Err(format!("Cloud Storage upload failed ({status}): {}", response.text().await.unwrap_or_default())),
            }
        })
    }
    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Vec<u8>, String>> {
        Box::pin(async move {
            let token = self.access_token().await?;
            let url = format!(
                "https://storage.googleapis.com/storage/v1/b/{}/o/{}?alt=media",
                self.bucket,
                url_encode(&self.object_name(key))
            );
            let response = http().get(url).bearer_auth(token).send().await.map_err(|e| format!("Cloud Storage download failed: {e}"))?;
            if !response.status().is_success() {
                return Err(format!("Cloud Storage download of {key} failed ({})", response.status()));
            }
            response.bytes().await.map(|b| b.to_vec()).map_err(|e| format!("Cloud Storage download failed: {e}"))
        })
    }
    fn describe(&self) -> String {
        format!("gs://{}/{}", self.bucket, self.prefix)
    }
}

// ── S3-compatible stores (AWS S3, Cloudflare R2, Backblaze B2, MinIO) ───

/// An S3-compatible bucket, with requests signed by AWS Signature V4 from an
/// access key (`AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY`, or the
/// `LLM_WIKI_S3_` names). `LLM_WIKI_S3_ENDPOINT` names the service (for R2,
/// `https://<account>.r2.cloudflarestorage.com`); unset, AWS in
/// `LLM_WIKI_S3_REGION` (default `us-east-1`; R2 and most others: `auto`).
/// Path-style URLs (`<endpoint>/<bucket>/<key>`), which they all accept.
pub struct S3Store {
    pub bucket: String,
    pub prefix: String,
    endpoint: String,
    region: String,
    access_key: String,
    secret_key: String,
}

fn env_first(names: &[&str]) -> Option<String> {
    names.iter().find_map(|n| std::env::var(n).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty()))
}

impl S3Store {
    /// From `LLM_WIKI_STORAGE=s3://bucket[/prefix]` and the environment.
    pub fn from_env(bucket: &str, prefix: &str) -> Result<Self, String> {
        let region = env_first(&["LLM_WIKI_S3_REGION", "AWS_REGION", "AWS_DEFAULT_REGION"]);
        let endpoint = env_first(&["LLM_WIKI_S3_ENDPOINT", "AWS_ENDPOINT_URL_S3", "AWS_ENDPOINT_URL"]);
        let region = region.unwrap_or_else(|| if endpoint.is_some() { "auto".into() } else { "us-east-1".into() });
        let endpoint = endpoint.unwrap_or_else(|| format!("https://s3.{region}.amazonaws.com"));
        let access_key = env_first(&["LLM_WIKI_S3_ACCESS_KEY_ID", "AWS_ACCESS_KEY_ID"]).ok_or("LLM_WIKI_STORAGE=s3:// needs an access key (AWS_ACCESS_KEY_ID)")?;
        let secret_key = env_first(&["LLM_WIKI_S3_SECRET_ACCESS_KEY", "AWS_SECRET_ACCESS_KEY"]).ok_or("LLM_WIKI_STORAGE=s3:// needs a secret key (AWS_SECRET_ACCESS_KEY)")?;
        if bucket.is_empty() {
            return Err("LLM_WIKI_STORAGE=s3:// needs a bucket name".into());
        }
        Ok(Self { bucket: bucket.into(), prefix: prefix.trim_matches('/').into(), endpoint: endpoint.trim_end_matches('/').into(), region, access_key, secret_key })
    }

    fn object_path(&self, key: &str) -> String {
        let name = if self.prefix.is_empty() { key.to_string() } else { format!("{}/{key}", self.prefix) };
        let encoded: Vec<String> = std::iter::once(self.bucket.as_str()).chain(name.split('/')).map(url_encode).collect();
        format!("/{}", encoded.join("/"))
    }

    /// A signed request for `method` on `key` (`payload` is the body).
    fn request(&self, method: reqwest::Method, key: &str, payload: &[u8]) -> Result<reqwest::RequestBuilder, String> {
        let path = self.object_path(key);
        let url = format!("{}{path}", self.endpoint);
        let host = reqwest::Url::parse(&url).map_err(|e| format!("S3 endpoint: {e}"))?.host_str().map(str::to_string).ok_or("S3 endpoint has no host")?;
        let host = match reqwest::Url::parse(&url).ok().and_then(|u| u.port()) {
            Some(port) => format!("{host}:{port}"),
            None => host,
        };
        let payload_hash = sha256_hex(payload);
        let amz_date = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
        let mut headers = std::collections::BTreeMap::new();
        headers.insert("host".to_string(), host);
        headers.insert("x-amz-content-sha256".to_string(), payload_hash.clone());
        headers.insert("x-amz-date".to_string(), amz_date.clone());
        let auth = sigv4_authorization(method.as_str(), &path, "", &headers, &payload_hash, &amz_date, &self.region, &self.access_key, &self.secret_key);
        let mut builder = http().request(method, url).header("Authorization", auth);
        for (name, value) in &headers {
            if name != "host" {
                builder = builder.header(name.as_str(), value.as_str());
            }
        }
        Ok(builder)
    }
}

pub(crate) fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.iter().map(|b| b ^ 0x36).collect::<Vec<u8>>());
    inner.update(message);
    let mut outer = Sha256::new();
    outer.update(block.iter().map(|b| b ^ 0x5c).collect::<Vec<u8>>());
    outer.update(inner.finalize());
    outer.finalize().into()
}

/// The `Authorization` header of AWS Signature V4 for service `s3`.
/// `headers` are the signed headers, lowercase names (host included);
/// `path` is already URI-encoded.
#[allow(clippy::too_many_arguments)]
fn sigv4_authorization(
    method: &str,
    path: &str,
    query: &str,
    headers: &std::collections::BTreeMap<String, String>,
    payload_hash: &str,
    amz_date: &str,
    region: &str,
    access_key: &str,
    secret_key: &str,
) -> String {
    let date = &amz_date[..8];
    let canonical_headers: String = headers.iter().map(|(k, v)| format!("{k}:{}\n", v.trim())).collect();
    let signed_headers = headers.keys().cloned().collect::<Vec<_>>().join(";");
    let canonical_request = format!("{method}\n{path}\n{query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}");
    let scope = format!("{date}/{region}/s3/aws4_request");
    let string_to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}", sha256_hex(canonical_request.as_bytes()));
    let k_date = hmac_sha256(format!("AWS4{secret_key}").as_bytes(), date.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, b"s3");
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let signature: String = hmac_sha256(&k_signing, string_to_sign.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    format!("AWS4-HMAC-SHA256 Credential={access_key}/{scope}, SignedHeaders={signed_headers}, Signature={signature}")
}

impl ObjectStore for S3Store {
    fn put<'a>(&'a self, key: &'a str, bytes: Vec<u8>) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            // Content-addressed: an object that exists already has these bytes.
            let head = self.request(reqwest::Method::HEAD, key, b"")?.send().await.map_err(|e| format!("S3 check failed: {e}"))?;
            if head.status().is_success() {
                return Ok(());
            }
            let response = self
                .request(reqwest::Method::PUT, key, &bytes)?
                .header("Content-Type", "application/octet-stream")
                .body(bytes)
                .send()
                .await
                .map_err(|e| format!("S3 upload failed: {e}"))?;
            if response.status().is_success() {
                Ok(())
            } else {
                Err(format!("S3 upload failed ({}): {}", response.status(), response.text().await.unwrap_or_default().chars().take(300).collect::<String>()))
            }
        })
    }
    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Vec<u8>, String>> {
        Box::pin(async move {
            let response = self.request(reqwest::Method::GET, key, b"")?.send().await.map_err(|e| format!("S3 download failed: {e}"))?;
            if !response.status().is_success() {
                return Err(format!("S3 download of {key} failed ({})", response.status()));
            }
            response.bytes().await.map(|b| b.to_vec()).map_err(|e| format!("S3 download failed: {e}"))
        })
    }
    fn describe(&self) -> String {
        format!("s3://{}/{} at {}", self.bucket, self.prefix, self.endpoint)
    }
}

// ── Durable files ───────────────────────────────────────────────────────

/// Content people create (and the project id); everything else is derived.
pub fn is_durable(rel: &str) -> bool {
    let rel = rel.trim_start_matches('/');
    if rel.is_empty() {
        return false;
    }
    if rel == ".llm-wiki/project.json" {
        return true;
    }
    let parts: Vec<&str> = rel.split('/').collect();
    if parts.iter().any(|p| p.starts_with(".tmp") || *p == ".cache" || *p == ".uploads" || *p == ".DS_Store") {
        return false;
    }
    // Each person's chats (see server::bridge::personal_chat_path).
    if let [".llm-wiki", "users", _user, rest @ ..] = parts.as_slice() {
        return matches!(rest, ["conversations.json"] | ["chat-preferences.json"] | ["chats", _, ..]);
    }
    !parts[0].starts_with('.')
}

fn object_key(sha: &str) -> String {
    format!("objects/{}/{}", &sha[..2], sha)
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// Durable files under `path` (a file or a folder), relative to `root`.
fn durable_files_under(root: &Path, path: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(rel_base) = path.strip_prefix(root) else { return out };
    if path.is_file() {
        let rel = rel_base.to_string_lossy().replace('\\', "/");
        if is_durable(&rel) {
            out.push(rel);
        }
        return out;
    }
    for entry in walkdir::WalkDir::new(path).into_iter().filter_map(Result::ok) {
        if entry.file_type().is_file() {
            if let Ok(rel) = entry.path().strip_prefix(root) {
                let rel = rel.to_string_lossy().replace('\\', "/");
                if is_durable(&rel) {
                    out.push(rel);
                }
            }
        }
    }
    out
}

pub struct Storage {
    pub store: Box<dyn ObjectStore>,
    /// Instance data folder; manifest roots are project folders relative to it.
    pub data_dir: PathBuf,
    /// Last manifest sequence this instance has applied, per root.
    synced: Mutex<HashMap<String, i64>>,
    /// Known hashes of local files by (size, mtime), per root, so unchanged
    /// files are not re-read.
    hashes: Mutex<HashMap<String, HashMap<String, (u64, u128, String)>>>,
}

fn stamp(path: &Path) -> Option<(u64, u128)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos();
    Some((meta.len(), mtime))
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FileVersion {
    pub version: i32,
    pub sha256: Option<String>,
    pub size: i64,
    pub deleted: bool,
    pub created_at: String,
    pub created_by: String,
}

async fn client() -> Result<crate::commands::source_index::Db, String> {
    let client = tenancy::schema_ready().await?;
    crate::commands::source_index::ensure_once(&client, "storage", SCHEMA_SQL).await.map_err(|e| format!("storage schema failed: {e}"))?;
    Ok(client)
}

impl Storage {
    pub fn new(store: Box<dyn ObjectStore>, data_dir: PathBuf) -> Self {
        Self { store, data_dir, synced: Mutex::new(HashMap::new()), hashes: Mutex::new(HashMap::new()) }
    }

    /// Manifest root for a project folder: its path inside the data folder,
    /// the same on every instance.
    pub fn root_of(&self, project_root: &Path) -> Option<String> {
        let rel = project_root.strip_prefix(&self.data_dir).ok()?;
        if rel.components().any(|c| matches!(c, Component::ParentDir)) {
            return None;
        }
        Some(rel.to_string_lossy().replace('\\', "/"))
    }

    fn abs(&self, root: &str) -> PathBuf {
        self.data_dir.join(root)
    }

    fn synced_seq(&self, root: &str) -> i64 {
        if let Some(seq) = self.synced.lock().ok().and_then(|m| m.get(root).copied()) {
            return seq;
        }
        std::fs::read_to_string(self.abs(root).join(".llm-wiki/sync-seq"))
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
    }

    fn set_synced_seq(&self, root: &str, seq: i64) {
        if let Ok(mut m) = self.synced.lock() {
            m.insert(root.to_string(), seq);
        }
        let dir = self.abs(root).join(".llm-wiki");
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(dir.join("sync-seq"), seq.to_string());
    }

    /// SHA-256 of a local file, from the cache when size and mtime match.
    fn local_sha(&self, root: &str, rel: &str, abs: &Path) -> Option<(String, i64)> {
        let (size, mtime) = stamp(abs)?;
        if let Some((s, m, sha)) = self.hashes.lock().ok().and_then(|h| h.get(root).and_then(|r| r.get(rel)).cloned()) {
            if s == size && m == mtime {
                return Some((sha, size as i64));
            }
        }
        let bytes = std::fs::read(abs).ok()?;
        let sha = sha256_hex(&bytes);
        self.remember(root, rel, abs, &sha);
        Some((sha, size as i64))
    }

    fn remember(&self, root: &str, rel: &str, abs: &Path, sha: &str) {
        if let (Some((size, mtime)), Ok(mut h)) = (stamp(abs), self.hashes.lock()) {
            h.entry(root.to_string()).or_default().insert(rel.to_string(), (size, mtime, sha.to_string()));
        }
    }

    /// Upload changed durable files under `paths` (files or folders inside
    /// the project) and record new versions. Files that no longer exist
    /// locally are recorded as deleted.
    pub async fn sync_up(&self, project_root: &Path, paths: &[PathBuf], user: &str) -> Result<usize, String> {
        let Some(root) = self.root_of(project_root) else { return Ok(0) };
        let mut rels: Vec<String> = Vec::new();
        for path in paths {
            if path.exists() {
                rels.extend(durable_files_under(project_root, path));
            } else if let Ok(rel) = path.strip_prefix(project_root) {
                let rel = rel.to_string_lossy().replace('\\', "/");
                if is_durable(&rel) {
                    rels.push(rel);
                }
            }
        }
        let client = client().await?;
        // Folders (existing or deleted): files recorded under them that are
        // gone locally were deleted.
        let mut folders: Vec<String> = Vec::new();
        for path in paths {
            if !path.is_file() {
                if let Ok(rel) = path.strip_prefix(project_root) {
                    let rel = rel.to_string_lossy().replace('\\', "/");
                    folders.push(if rel.is_empty() { rel } else { format!("{rel}/") });
                }
            }
        }
        for prefix in folders {
            let rows = client
                .query(
                    "SELECT path FROM llmwiki_files WHERE root = $1 AND NOT deleted AND starts_with(path, $2)",
                    &[&root, &prefix],
                )
                .await
                .map_err(|e| format!("manifest lookup failed: {e}"))?;
            rels.extend(rows.iter().map(|r| r.get::<_, String>(0)).filter(|rel| !project_root.join(rel).exists()));
        }
        rels.sort();
        rels.dedup();
        if rels.is_empty() {
            return Ok(0);
        }
        let current: HashMap<String, (Option<String>, bool)> = client
            .query("SELECT path, sha256, deleted FROM llmwiki_files WHERE root = $1 AND path = ANY($2)", &[&root, &rels])
            .await
            .map_err(|e| format!("manifest lookup failed: {e}"))?
            .iter()
            .map(|r| (r.get(0), (r.get(1), r.get(2))))
            .collect();
        let mut changed = 0;
        for rel in rels {
            let abs = project_root.join(&rel);
            let (sha, size, deleted) = match self.local_sha(&root, &rel, &abs) {
                Some((sha, size)) => {
                    if current.get(&rel).is_some_and(|(s, d)| !d && s.as_deref() == Some(sha.as_str())) {
                        continue;
                    }
                    let bytes = std::fs::read(&abs).map_err(|e| format!("read {}: {e}", abs.display()))?;
                    self.store.put(&object_key(&sha), bytes).await?;
                    (Some(sha), size, false)
                }
                None => {
                    if current.get(&rel).map(|(_, d)| *d).unwrap_or(true) {
                        continue; // never recorded, or already deleted
                    }
                    (None, 0, true)
                }
            };
            let row = client
                .query_one(
                    "WITH r AS (INSERT INTO llmwiki_file_roots (root, seq) VALUES ($1, 1) \
                       ON CONFLICT (root) DO UPDATE SET seq = llmwiki_file_roots.seq + 1 RETURNING seq) \
                     INSERT INTO llmwiki_files (root, path, version, seq, sha256, size, deleted, updated_by) \
                     SELECT $1, $2, 1, r.seq, $3, $4, $5, $6 FROM r \
                     ON CONFLICT (root, path) DO UPDATE SET version = llmwiki_files.version + 1, seq = EXCLUDED.seq, \
                       sha256 = EXCLUDED.sha256, size = EXCLUDED.size, deleted = EXCLUDED.deleted, updated_at = now(), updated_by = EXCLUDED.updated_by \
                     RETURNING version",
                    &[&root, &rel, &sha, &size, &deleted, &user],
                )
                .await
                .map_err(|e| format!("manifest update failed: {e}"))?;
            let version: i32 = row.get(0);
            client
                .execute(
                    "INSERT INTO llmwiki_file_versions (root, path, version, sha256, size, deleted, created_by) VALUES ($1,$2,$3,$4,$5,$6,$7) \
                     ON CONFLICT DO NOTHING",
                    &[&root, &rel, &version, &sha, &size, &deleted, &user],
                )
                .await
                .map_err(|e| format!("version history failed: {e}"))?;
            changed += 1;
        }
        Ok(changed)
    }

    /// Bring this instance's copy of a project up to date with the manifest.
    /// Returns the number of files written or removed.
    pub async fn pull(&self, project_root: &Path) -> Result<usize, String> {
        let Some(root) = self.root_of(project_root) else { return Ok(0) };
        let client = client().await?;
        let latest: i64 = client
            .query_opt("SELECT seq FROM llmwiki_file_roots WHERE root = $1", &[&root])
            .await
            .map_err(|e| format!("manifest lookup failed: {e}"))?
            .map(|r| r.get(0))
            .unwrap_or(0);
        let since = self.synced_seq(&root);
        if latest <= since {
            return Ok(0);
        }
        let rows = client
            .query(
                "SELECT path, sha256, deleted, seq FROM llmwiki_files WHERE root = $1 AND seq > $2 ORDER BY seq",
                &[&root, &since],
            )
            .await
            .map_err(|e| format!("manifest lookup failed: {e}"))?;
        let mut applied = 0;
        for row in rows {
            let rel: String = row.get(0);
            let sha: Option<String> = row.get(1);
            let deleted: bool = row.get(2);
            let Some(abs) = safe_join(project_root, &rel) else { continue };
            if deleted {
                if abs.exists() {
                    let _ = std::fs::remove_file(&abs);
                    applied += 1;
                }
                continue;
            }
            let Some(sha) = sha else { continue };
            let local_same = self.local_sha(&root, &rel, &abs).is_some_and(|(local, _)| local == sha);
            if local_same {
                continue;
            }
            let bytes = self.store.get(&object_key(&sha)).await?;
            if let Some(parent) = abs.parent() {
                std::fs::create_dir_all(parent).map_err(|e| format!("write {}: {e}", abs.display()))?;
            }
            let tmp = abs.with_extension(format!("tmp-{}", uuid::Uuid::new_v4().simple()));
            std::fs::write(&tmp, bytes).map_err(|e| format!("write {}: {e}", abs.display()))?;
            std::fs::rename(&tmp, &abs).map_err(|e| format!("write {}: {e}", abs.display()))?;
            self.remember(&root, &rel, &abs, &sha);
            applied += 1;
        }
        self.set_synced_seq(&root, latest);
        Ok(applied)
    }

    /// First sight of a project created before durable storage: upload all of
    /// its durable files once.
    pub async fn adopt(&self, project_root: &Path, user: &str) -> Result<usize, String> {
        let Some(root) = self.root_of(project_root) else { return Ok(0) };
        let client = client().await?;
        let known = client
            .query_opt("SELECT 1 FROM llmwiki_file_roots WHERE root = $1", &[&root])
            .await
            .map_err(|e| format!("manifest lookup failed: {e}"))?
            .is_some();
        if known || !project_root.exists() {
            return Ok(0);
        }
        let n = self.sync_up(project_root, &[project_root.to_path_buf()], user).await?;
        let latest: i64 = client
            .query_opt("SELECT seq FROM llmwiki_file_roots WHERE root = $1", &[&root])
            .await
            .map_err(|e| format!("manifest lookup failed: {e}"))?
            .map(|r| r.get(0))
            .unwrap_or(0);
        self.set_synced_seq(&root, latest);
        Ok(n)
    }

    pub async fn versions(&self, project_root: &Path, rel: &str) -> Result<Vec<FileVersion>, String> {
        let Some(root) = self.root_of(project_root) else { return Ok(Vec::new()) };
        let rows = client()
            .await?
            .query(
                "SELECT version, sha256, size, deleted, to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), created_by \
                 FROM llmwiki_file_versions WHERE root = $1 AND path = $2 ORDER BY version DESC",
                &[&root, &rel],
            )
            .await
            .map_err(|e| format!("version history failed: {e}"))?;
        Ok(rows
            .iter()
            .map(|r| FileVersion { version: r.get(0), sha256: r.get(1), size: r.get(2), deleted: r.get(3), created_at: r.get(4), created_by: r.get(5) })
            .collect())
    }

    /// Bytes of one recorded version.
    pub async fn version_bytes(&self, project_root: &Path, rel: &str, version: i32) -> Result<Vec<u8>, String> {
        let root = self.root_of(project_root).ok_or("not a project folder")?;
        let row = client()
            .await?
            .query_opt(
                "SELECT sha256 FROM llmwiki_file_versions WHERE root = $1 AND path = $2 AND version = $3",
                &[&root, &rel, &version],
            )
            .await
            .map_err(|e| format!("version history failed: {e}"))?
            .ok_or_else(|| format!("No version {version} of {rel}"))?;
        let sha: Option<String> = row.get(0);
        let sha = sha.ok_or("That version is a deletion")?;
        self.store.get(&object_key(&sha)).await
    }
}

fn safe_join(root: &Path, rel: &str) -> Option<PathBuf> {
    let rel = Path::new(rel);
    if rel.is_absolute() || rel.components().any(|c| !matches!(c, Component::Normal(_))) {
        return None;
    }
    Some(root.join(rel))
}

#[cfg(test)]
mod tests {
    /// AWS's published Signature V4 example ("GET Object", s3 docs): the
    /// same inputs must give the same signature.
    #[test]
    fn sigv4_matches_the_aws_example() {
        let mut headers = std::collections::BTreeMap::new();
        headers.insert("host".to_string(), "examplebucket.s3.amazonaws.com".to_string());
        headers.insert("range".to_string(), "bytes=0-9".to_string());
        headers.insert("x-amz-content-sha256".to_string(), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_string());
        headers.insert("x-amz-date".to_string(), "20130524T000000Z".to_string());
        let auth = sigv4_authorization(
            "GET",
            "/test.txt",
            "",
            &headers,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            "20130524T000000Z",
            "us-east-1",
            "AKIAIOSFODNN7EXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        );
        assert_eq!(
            auth,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, \
             SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, \
             Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
    }

    #[test]
    fn hmac_matches_rfc_4231_case_2() {
        let mac: String = hmac_sha256(b"Jefe", b"what do ya want for nothing?").iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(mac, "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
    }

    use super::*;

    #[test]
    fn durable_rules() {
        assert!(is_durable("raw/sources/a.pdf"));
        assert!(is_durable("wiki/concepts/x.md"));
        assert!(is_durable("wiki/media/doc/img-1.png"));
        assert!(is_durable("schema.md"));
        assert!(is_durable(".llm-wiki/project.json"));
        assert!(!is_durable(".llm-wiki/ingest-queue.json"));
        assert!(is_durable(".llm-wiki/users/usr_1/conversations.json"));
        assert!(is_durable(".llm-wiki/users/usr_1/chat-preferences.json"));
        assert!(is_durable(".llm-wiki/users/usr_1/chats/conv_1.json"));
        assert!(!is_durable(".llm-wiki/users/usr_1/scratch.json"));
        assert!(!is_durable(".llm-wiki/chats/conv_1.json"));
        assert!(!is_durable("raw/sources/.cache/a.pdf.txt"));
        assert!(!is_durable(".uploads/1/a.pdf"));
        assert!(safe_join(Path::new("/r"), "../etc/passwd").is_none());
        assert!(safe_join(Path::new("/r"), "/etc/passwd").is_none());
    }

    /// Objects in an S3-compatible store: put, get, put again (kept), and a
    /// missing key. Needs LLM_WIKI_TEST_S3_BUCKET and the S3 settings.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn s3_store_puts_and_gets_objects() {
        let Ok(name) = std::env::var("LLM_WIKI_TEST_S3_BUCKET") else { return };
        let store = S3Store::from_env(&name, &format!("test-{}", uuid::Uuid::new_v4().simple())).unwrap();
        let key = "objects/ab/a key with spaces+plus";
        store.put(key, b"first".to_vec()).await.unwrap();
        assert_eq!(store.get(key).await.unwrap(), b"first");
        store.put(key, b"second".to_vec()).await.unwrap();
        assert_eq!(store.get(key).await.unwrap(), b"first", "content-addressed: an existing object is kept");
        assert!(store.get("objects/zz/missing").await.is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn two_instances_share_files_and_history() {
        use crate::commands::source_index::{set_active_config, SourceIndexConfig};
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else {
            return;
        };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let base = std::env::temp_dir().join(format!("llm-wiki-storage-{}", uuid::Uuid::new_v4()));
        let bucket = base.join("bucket");
        // With LLM_WIKI_TEST_S3_BUCKET (and the S3 settings), through a real
        // S3-compatible store instead of a folder.
        let run = uuid::Uuid::new_v4().simple().to_string();
        let store = || -> Box<dyn ObjectStore> {
            match std::env::var("LLM_WIKI_TEST_S3_BUCKET") {
                Ok(name) => Box::new(S3Store::from_env(&name, &format!("test-{run}")).unwrap()),
                Err(_) => Box::new(LocalStore { root: bucket.clone() }),
            }
        };
        let a = Storage::new(store(), base.join("a"));
        let b = Storage::new(store(), base.join("b"));
        let project = format!("workspaces/projects/p{}/Notes", uuid::Uuid::new_v4().simple());
        let (pa, pb) = (a.data_dir.join(&project), b.data_dir.join(&project));

        // Instance A has an existing project: adopted once.
        std::fs::create_dir_all(pa.join("wiki")).unwrap();
        std::fs::create_dir_all(pa.join(".llm-wiki")).unwrap();
        std::fs::create_dir_all(pa.join("raw/sources/.cache")).unwrap();
        std::fs::write(pa.join("schema.md"), "# Schema").unwrap();
        std::fs::write(pa.join(".llm-wiki/project.json"), "{\"id\":\"x\"}").unwrap();
        std::fs::write(pa.join(".llm-wiki/ingest-queue.json"), "[]").unwrap();
        std::fs::write(pa.join("raw/sources/.cache/a.txt"), "derived").unwrap();
        assert_eq!(a.adopt(&pa, "asha").await.unwrap(), 2, "schema + project id; derived files skipped");
        assert_eq!(a.adopt(&pa, "asha").await.unwrap(), 0, "only once");

        // Instance B starts empty and pulls everything durable.
        assert_eq!(b.pull(&pb).await.unwrap(), 2);
        assert_eq!(std::fs::read_to_string(pb.join("schema.md")).unwrap(), "# Schema");
        assert!(!pb.join(".llm-wiki/ingest-queue.json").exists());

        // A writes a page twice; B sees the latest; history has both.
        std::fs::write(pa.join("wiki/page.md"), "v1").unwrap();
        a.sync_up(&pa, &[pa.join("wiki/page.md")], "asha").await.unwrap();
        std::fs::write(pa.join("wiki/page.md"), "v2").unwrap();
        a.sync_up(&pa, &[pa.join("wiki/page.md")], "ravi").await.unwrap();
        assert_eq!(a.sync_up(&pa, &[pa.join("wiki/page.md")], "ravi").await.unwrap(), 0, "unchanged content is not a version");
        b.pull(&pb).await.unwrap();
        assert_eq!(std::fs::read_to_string(pb.join("wiki/page.md")).unwrap(), "v2");
        let history = b.versions(&pb, "wiki/page.md").await.unwrap();
        assert_eq!(history.iter().map(|v| (v.version, v.created_by.as_str())).collect::<Vec<_>>(), vec![(2, "ravi"), (1, "asha")]);
        assert_eq!(b.version_bytes(&pb, "wiki/page.md", 1).await.unwrap(), b"v1");

        // B deletes a folder; A's copy follows.
        std::fs::remove_dir_all(pb.join("wiki")).unwrap();
        b.sync_up(&pb, &[pb.join("wiki")], "ravi").await.unwrap();
        a.pull(&pa).await.unwrap();
        assert!(!pa.join("wiki/page.md").exists());
        assert!(b.versions(&pb, "wiki/page.md").await.unwrap()[0].deleted);

        // A person's chat, deleted with the whole project as the synced path
        // (what the server does after every write), stays deleted.
        let chat = ".llm-wiki/users/usr_a/chats/c1.json";
        std::fs::create_dir_all(pa.join(".llm-wiki/users/usr_a/chats")).unwrap();
        std::fs::write(pa.join(chat), "[]").unwrap();
        assert_eq!(a.sync_up(&pa, &[pa.clone()], "asha").await.unwrap(), 1);
        b.pull(&pb).await.unwrap();
        assert!(pb.join(chat).exists());
        std::fs::remove_file(pa.join(chat)).unwrap();
        assert_eq!(a.sync_up(&pa, &[pa.clone()], "asha").await.unwrap(), 1, "deletion recorded");
        b.pull(&pb).await.unwrap();
        assert!(!pb.join(chat).exists());

        let client = client().await.unwrap();
        let root = a.root_of(&pa).unwrap();
        for table in ["llmwiki_files", "llmwiki_file_versions", "llmwiki_file_roots"] {
            client.execute(&format!("DELETE FROM {table} WHERE root = $1"), &[&root]).await.unwrap();
        }
        let _ = std::fs::remove_dir_all(base);
        set_active_config(None);
    }
}
