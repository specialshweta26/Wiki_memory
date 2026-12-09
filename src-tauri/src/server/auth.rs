//! Sign-in for the standalone server: Argon2 password hashes on the tenancy
//! users, and server-side sessions referenced by an HttpOnly cookie. Session
//! tokens are random and stored only as SHA-256 hashes.

use std::path::Path;

use argon2::password_hash::{rand_core::OsRng, PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;

use crate::commands::tenancy::{self, hash_key, Identity};

pub const SESSION_COOKIE: &str = "lw_session";
const SESSION_DAYS: i32 = 14;
pub const MIN_PASSWORD_CHARS: usize = 10;

const SCHEMA_SQL: &str = r#"
ALTER TABLE llmwiki_users ADD COLUMN IF NOT EXISTS password_hash text;
CREATE TABLE IF NOT EXISTS llmwiki_sessions (
    token_hash text        PRIMARY KEY,
    user_id    text        NOT NULL REFERENCES llmwiki_users(id) ON DELETE CASCADE,
    created_at timestamptz NOT NULL DEFAULT now(),
    expires_at timestamptz NOT NULL
);
CREATE INDEX IF NOT EXISTS llmwiki_sessions_user ON llmwiki_sessions (user_id);
"#;

async fn client() -> Result<crate::commands::source_index::Db, String> {
    // Admin schema adds the columns sign-in checks (disabled_at).
    let client = super::admin::client().await?;
    crate::commands::source_index::ensure_once(&client, "auth", SCHEMA_SQL).await.map_err(|e| format!("auth schema failed: {e}"))?;
    Ok(client)
}

pub fn hash_password(password: &str) -> Result<String, String> {
    if password.chars().count() < MIN_PASSWORD_CHARS {
        return Err(format!("Passwords need at least {MIN_PASSWORD_CHARS} characters"));
    }
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| format!("password hashing failed: {e}"))
}

pub fn verify_password(password: &str, stored: &str) -> bool {
    PasswordHash::new(stored)
        .map(|parsed| Argon2::default().verify_password(password.as_bytes(), &parsed).is_ok())
        .unwrap_or(false)
}

pub async fn set_password(user_id: &str, password: &str) -> Result<(), String> {
    let hash = hash_password(password)?;
    let client = client().await?;
    client
        .execute("UPDATE llmwiki_users SET password_hash = $2 WHERE id = $1", &[&user_id, &hash])
        .await
        .map_err(|e| format!("set password failed: {e}"))?;
    // A new password signs out every existing session.
    client
        .execute("DELETE FROM llmwiki_sessions WHERE user_id = $1", &[&user_id])
        .await
        .map_err(|e| format!("set password failed: {e}"))?;
    Ok(())
}

/// Check email and password; on success create a session and return its
/// token (shown to the browser once, as a cookie).
pub async fn login(email: &str, password: &str) -> Result<Option<String>, String> {
    let client = client().await?;
    let row = client
        .query_opt(
            "SELECT id, password_hash FROM llmwiki_users WHERE email = $1 AND disabled_at IS NULL",
            &[&email.trim().to_lowercase()],
        )
        .await
        .map_err(|e| format!("login failed: {e}"))?;
    // Unknown emails still pay for one hash check, so timing does not reveal
    // which addresses have accounts.
    static DUMMY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let dummy = DUMMY.get_or_init(|| hash_password("timing-equaliser-password").unwrap_or_default());
    let (user_id, stored) = match &row {
        Some(row) => (Some(row.get::<_, String>(0)), row.get::<_, Option<String>>(1).unwrap_or_default()),
        None => (None, String::new()),
    };
    let ok = verify_password(password, if stored.is_empty() { dummy } else { &stored });
    let Some(user_id) = user_id.filter(|_| ok && !stored.is_empty()) else {
        return Ok(None);
    };
    let token = format!("lws_{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    client
        .execute(
            &format!(
                "INSERT INTO llmwiki_sessions (token_hash, user_id, expires_at) VALUES ($1, $2, now() + interval '{SESSION_DAYS} days')"
            ),
            &[&hash_key(&token), &user_id],
        )
        .await
        .map_err(|e| format!("login failed: {e}"))?;
    Ok(Some(token))
}

pub async fn logout(token: &str) -> Result<(), String> {
    let client = client().await?;
    client
        .execute("DELETE FROM llmwiki_sessions WHERE token_hash = $1", &[&hash_key(token)])
        .await
        .map_err(|e| format!("logout failed: {e}"))?;
    Ok(())
}

/// The signed-in identity for a session token, or `None` when the session is
/// unknown or expired.
pub async fn session_identity(token: &str) -> Result<Option<Identity>, String> {
    // Release this connection before `identity_for_user` takes one: holding
    // two at once deadlocks the pool when many requests sign in together.
    let row = {
        let client = client().await?;
        client
            .query_opt(
                "SELECT s.user_id FROM llmwiki_sessions s JOIN llmwiki_users u ON u.id = s.user_id \
                 WHERE s.token_hash = $1 AND s.expires_at > now() AND u.disabled_at IS NULL",
                &[&hash_key(token)],
            )
            .await
            .map_err(|e| format!("session lookup failed: {e}"))?
    };
    match row {
        Some(row) => tenancy::identity_for_user(&row.get::<_, String>(0)).await,
        None => Ok(None),
    }
}

/// Initialize the configured admin, including an account left without a
/// password by an interrupted bootstrap.
pub async fn bootstrap(admin_email: &str, admin_password: &str, org_name: &str, data_dir: &Path) -> Result<bool, String> {
    let db = client().await?;
    let existing = db
        .query_opt(
            "SELECT id, (role = 'admin' AND disabled_at IS NULL AND password_hash IS NULL) \
             FROM llmwiki_users WHERE email = $1",
            &[&admin_email.trim().to_lowercase()],
        )
        .await
        .map_err(|e| format!("bootstrap failed: {e}"))?;
    drop(db);
    if existing.as_ref().is_some_and(|row| !row.get::<_, bool>(1)) {
        return Ok(false);
    }

    let hash = hash_password(admin_password)
        .map_err(|e| format!("LLM_WIKI_ADMIN_PASSWORD: {e}"))?;
    let admin_id = match existing {
        Some(row) => row.get::<_, String>(0),
        None => {
            let org = tenancy::create_org(org_name).await?;
            tenancy::create_shared_workspace(&org.id, "Company", &data_dir.join("shared").join("company"), "viewer").await?;
            let (admin, _) = tenancy::create_user(&org.id, admin_email, "Admin", "admin", &data_dir.join("users")).await?;
            admin.id
        }
    };
    let updated = client().await?
        .execute(
            "UPDATE llmwiki_users SET password_hash = $2 \
             WHERE id = $1 AND role = 'admin' AND disabled_at IS NULL AND password_hash IS NULL",
            &[&admin_id, &hash],
        )
        .await
        .map_err(|e| format!("bootstrap failed: {e}"))?;
    Ok(updated == 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passwords_hash_and_verify() {
        assert!(hash_password("short").is_err());
        let hash = hash_password("correct horse battery").unwrap();
        assert!(hash.starts_with("$argon2"));
        assert!(verify_password("correct horse battery", &hash));
        assert!(!verify_password("wrong horse battery", &hash));
        assert!(!verify_password("anything", "not-a-hash"));
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn bootstrap_login_session_logout() {
        use crate::commands::source_index::{set_active_config, SourceIndexConfig};
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else {
            return;
        };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let root = std::env::temp_dir().join(format!("llm-wiki-auth-{}", uuid::Uuid::new_v4()));
        let email = format!("admin-{}@example.com", uuid::Uuid::new_v4().simple());
        assert!(bootstrap(&email, "short", "Acme", &root).await.unwrap_err().contains("LLM_WIKI_ADMIN_PASSWORD"));
        assert!(!root.exists());
        assert!(bootstrap(&email, "a long admin password", "Acme", &root).await.unwrap());
        assert!(!bootstrap(&email, "a different admin password", "Acme", &root).await.unwrap(), "second start is a no-op");
        assert!(login(&email, "wrong password!!").await.unwrap().is_none());
        assert!(login("nobody@example.com", "a long admin password").await.unwrap().is_none());
        let token = login(&email.to_uppercase(), "a long admin password").await.unwrap().expect("login");
        let me = session_identity(&token).await.unwrap().expect("session");
        assert_eq!(me.user.role, "admin");
        assert!(me.personal().is_some());
        assert!(me.workspaces.iter().any(|w| w.workspace.name == "Company" && w.role == "editor"));
        logout(&token).await.unwrap();
        assert!(session_identity(&token).await.unwrap().is_none());
        {
            let db = client().await.unwrap();
            db.execute("UPDATE llmwiki_users SET password_hash = NULL WHERE id = $1", &[&me.user.id]).await.unwrap();
        }
        assert!(bootstrap(&email, "a recovered admin password", "Acme", &root).await.unwrap());
        let token = login(&email, "a recovered admin password").await.unwrap().expect("recovered login");
        assert_eq!(session_identity(&token).await.unwrap().unwrap().user.id, me.user.id);
        tenancy::delete_user(&me.user.id).await.unwrap();
        let client = client().await.unwrap();
        client.execute("DELETE FROM llmwiki_orgs WHERE id = $1", &[&me.org.id]).await.unwrap();
        let _ = std::fs::remove_dir_all(root);
        set_active_config(None);
    }
}
