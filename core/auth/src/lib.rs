//! Authentication for the HTTP API: user accounts and their roles, browser
//! sessions, API tokens, login throttling and webhook secrets.
//!
//! Secrets are generated from the OS RNG and stored hashed: passwords with
//! Argon2id, and session ids and API tokens (256 random bits each) with
//! SHA-256. Plaintext is returned exactly once, when it is created.

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rand::rngs::OsRng;
use rand::RngCore;
use sha2::{Digest, Sha256};
use sqlx::{Row, SqlitePool};
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const ADMIN_USER: &str = "admin";
pub const MIN_PASSWORD_LEN: usize = 12;
const TOKEN_PREFIX: &str = "aegis_";
/// Don't rewrite `last_seen` on every request.
const TOUCH_INTERVAL_SECS: i64 = 60;

fn random_string(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    OsRng.fill_bytes(&mut buf);
    URL_SAFE_NO_PAD.encode(buf)
}

/// SHA-256 hex digest; used to store high-entropy secrets.
pub fn sha256_hex(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}

fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339()
}

fn hash_password(password: &str) -> Result<String, anyhow::Error> {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| anyhow::anyhow!("Password hashing failed: {}", e))
}

fn verify_password(password: &str, hash: &str) -> bool {
    PasswordHash::new(hash)
        .map(|parsed| {
            Argon2::default()
                .verify_password(password.as_bytes(), &parsed)
                .is_ok()
        })
        .unwrap_or(false)
}

#[derive(Debug, Clone)]
pub struct AuthConfig {
    /// A session ends after this long without requests.
    pub session_idle: Duration,
    /// A session ends this long after login, however active.
    pub session_absolute: Duration,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            session_idle: Duration::from_secs(2 * 3600),
            session_absolute: Duration::from_secs(24 * 3600),
        }
    }
}

/// What a user may do. Each role includes the ones below it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    /// Read-only: dashboards, logs, events.
    Viewer,
    /// Also deploy, roll back, and start, stop or restart apps.
    Deployer,
    /// Everything, including users, settings, secrets and domains.
    Admin,
}

impl Role {
    pub const ALL: [Role; 3] = [Role::Viewer, Role::Deployer, Role::Admin];

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Deployer => "deployer",
            Self::Admin => "admin",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "viewer" => Some(Self::Viewer),
            "deployer" => Some(Self::Deployer),
            "admin" => Some(Self::Admin),
            _ => None,
        }
    }
}

/// Usernames: 1-64 characters, lowercase letters, digits, `.`, `_`, `-`,
/// starting with a letter or digit.
pub fn validate_username(name: &str) -> Result<(), String> {
    let mut chars = name.chars();
    let ok = matches!(chars.next(), Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
        && name.len() <= 64;
    if ok {
        Ok(())
    } else {
        Err(format!(
            "'{}' is not a valid username: use 1-64 lowercase letters, digits, '.', '_' or '-', starting with a letter or digit",
            name
        ))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct UserInfo {
    pub username: String,
    pub role: Role,
    pub created_at: String,
    pub password_changed_at: String,
    /// The apps (project ids) the user may see; `None`: all of them.
    pub apps: Option<Vec<String>>,
    /// Granted access to the server's Docker containers and logs.
    pub docker_access: bool,
    /// The owner (the first admin account) always has Docker access.
    pub owner: bool,
}

/// What a request may see of the apps: those a user isn't given, and those
/// hidden behind a password the session hasn't entered.
#[derive(Debug, Clone, Default)]
pub struct Visibility {
    /// Project ids the user may see; `None`: all.
    allowed: Option<std::collections::HashSet<String>>,
    /// Hidden apps this session has not unlocked.
    locked: std::collections::HashSet<String>,
    /// Every password-hidden app, unlocked or not.
    protected: std::collections::HashSet<String>,
}

impl Visibility {
    /// Sees everything (API tokens, admins without hidden apps).
    pub fn all() -> Self {
        Self::default()
    }

    /// Sees only these apps (a hub passing on what a user may see on a server).
    pub fn only(ids: impl IntoIterator<Item = String>) -> Self {
        Self {
            allowed: Some(ids.into_iter().collect()),
            ..Self::default()
        }
    }

    /// True when the request must act as if the app does not exist.
    pub fn hides(&self, project_id: &str) -> bool {
        self.locked.contains(project_id)
            || self
                .allowed
                .as_ref()
                .is_some_and(|allowed| !allowed.contains(project_id))
    }

    /// True when nothing is hidden (lets callers skip filtering).
    pub fn sees_all(&self) -> bool {
        self.allowed.is_none() && self.locked.is_empty()
    }

    /// True when the app has a hide password, unlocked or not.
    pub fn is_protected(&self, project_id: &str) -> bool {
        self.protected.contains(project_id)
    }

    /// True when the user's account limits them to a list of apps.
    pub fn is_restricted(&self) -> bool {
        self.allowed.is_some()
    }

    /// True when the user may unlock this app (it is in their list).
    pub fn may_unlock(&self, project_id: &str) -> bool {
        self.allowed
            .as_ref()
            .is_none_or(|allowed| allowed.contains(project_id))
    }
}

/// Why a user change was refused.
#[derive(Debug, PartialEq)]
pub enum UserError {
    Invalid(String),
    NotFound,
    Exists,
    /// The change would leave no admin.
    LastAdmin,
}

impl std::fmt::Display for UserError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(m) => write!(f, "{}", m),
            Self::NotFound => write!(f, "No such user"),
            Self::Exists => write!(f, "A user with that name already exists"),
            Self::LastAdmin => write!(f, "There must always be at least one admin"),
        }
    }
}

impl std::error::Error for UserError {}

/// What an API token may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenScope {
    /// Read-only requests.
    Read,
    /// Everything except managing tokens and passwords.
    Deploy,
    /// A hub server: acts on this server for any of the hub's users, with
    /// the role the hub names. Only the owner can create one.
    Hub,
}

impl TokenScope {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Deploy => "deploy",
            Self::Hub => "hub",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "read" => Some(Self::Read),
            "deploy" => Some(Self::Deploy),
            "hub" => Some(Self::Hub),
            _ => None,
        }
    }
}

/// A user's optional sign-in rules; both are off by default.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UserRules {
    /// Addresses or CIDR ranges the user may sign in from; empty: anywhere.
    pub allowed_ips: Vec<String>,
    /// At most this many different IP addresses signed in at once; `None`: no limit.
    pub max_ips: Option<u32>,
}

/// An open session, for the "signed-in devices" list.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionInfo {
    /// Pass to `revoke_session`.
    pub id: String,
    pub ip: String,
    pub user_agent: String,
    pub created_at: i64,
    pub last_seen: i64,
}

/// What a user may do on one server besides the hub.
#[derive(Debug, Clone, PartialEq)]
pub struct ServerGrant {
    pub server_id: String,
    pub role: Role,
    /// Project ids on that server; `None`: every app.
    pub apps: Option<Vec<String>>,
}

/// A server managed from this hub.
#[derive(Debug, Clone, PartialEq)]
pub struct ServerRecord {
    pub id: String,
    pub name: String,
    pub url: String,
    /// SHA-256 fingerprint (lowercase hex) the server's certificate must have.
    pub pin: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone)]
pub struct NewSession {
    /// Cookie value; not stored.
    pub token: String,
    pub csrf_token: String,
    pub expires_at: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Session {
    pub username: String,
    pub role: Role,
    pub csrf_token: String,
    pub created_at: i64,
    /// When the session will expire if it stays idle (unix seconds).
    pub expires_at: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TokenInfo {
    pub id: String,
    pub name: String,
    pub scope: TokenScope,
    pub created_at: String,
    pub last_used_at: Option<String>,
    pub revoked: bool,
}

#[derive(Debug, Clone)]
pub struct NewToken {
    pub info: TokenInfo,
    /// Shown once; only its hash is stored.
    pub token: String,
}

#[derive(Clone)]
pub struct AuthStore {
    pool: SqlitePool,
    config: AuthConfig,
    /// Verified against when the user doesn't exist, so response time
    /// doesn't reveal which usernames exist.
    dummy_hash: std::sync::Arc<String>,
    /// Each Argon2 check uses ~19 MiB; cap how many run at once so a flood
    /// of sign-in attempts can't exhaust memory.
    verify_permits: std::sync::Arc<tokio::sync::Semaphore>,
}

/// Concurrent password checks allowed at once.
const MAX_CONCURRENT_PASSWORD_CHECKS: usize = 4;

impl AuthStore {
    pub fn new(pool: SqlitePool, config: AuthConfig) -> Result<Self, anyhow::Error> {
        Ok(Self {
            pool,
            config,
            dummy_hash: std::sync::Arc::new(hash_password(&random_string(16))?),
            verify_permits: std::sync::Arc::new(tokio::sync::Semaphore::new(
                MAX_CONCURRENT_PASSWORD_CHECKS,
            )),
        })
    }

    pub fn config(&self) -> &AuthConfig {
        &self.config
    }

    pub async fn has_users(&self) -> Result<bool, anyhow::Error> {
        let row = sqlx::query("SELECT COUNT(*) FROM users")
            .fetch_one(&self.pool)
            .await?;
        Ok(row.try_get::<i64, _>(0)? > 0)
    }

    /// Creates the `admin` account with a random password when no account
    /// exists yet, and returns that password. Returns `None` otherwise.
    pub async fn bootstrap_admin(&self) -> Result<Option<String>, anyhow::Error> {
        if self.has_users().await? {
            return Ok(None);
        }
        let password = random_string(18);
        let hash = hash_blocking(password.clone()).await?;
        let now = now_rfc3339();
        sqlx::query(
            "INSERT INTO users (username, password_hash, created_at, password_changed_at, role) VALUES (?, ?, ?, ?, 'admin')",
        )
        .bind(ADMIN_USER)
        .bind(hash)
        .bind(&now)
        .bind(&now)
        .execute(&self.pool)
        .await?;
        Ok(Some(password))
    }

    /// Sets a user's password (creating the user if needed: `admin` as an
    /// admin, anyone else as a viewer) and ends all of their sessions.
    pub async fn set_password(&self, username: &str, password: &str) -> Result<(), anyhow::Error> {
        if password.chars().count() < MIN_PASSWORD_LEN {
            anyhow::bail!("Password must be at least {} characters", MIN_PASSWORD_LEN);
        }
        let hash = hash_blocking(password.to_string()).await?;
        let now = now_rfc3339();
        sqlx::query(
            "INSERT INTO users (username, password_hash, created_at, password_changed_at, role) VALUES (?, ?, ?, ?, ?)
             ON CONFLICT(username) DO UPDATE SET password_hash = excluded.password_hash, password_changed_at = excluded.password_changed_at",
        )
        .bind(username)
        .bind(hash)
        .bind(&now)
        .bind(&now)
        .bind(if username == ADMIN_USER {
            Role::Admin.as_str()
        } else {
            Role::Viewer.as_str()
        })
        .execute(&self.pool)
        .await?;
        sqlx::query("DELETE FROM sessions WHERE username = ?")
            .bind(username)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Checks a username/password pair in constant-ish time.
    pub async fn verify_login(
        &self,
        username: &str,
        password: &str,
    ) -> Result<bool, anyhow::Error> {
        let stored: Option<String> =
            sqlx::query("SELECT password_hash FROM users WHERE username = ?")
                .bind(username)
                .fetch_optional(&self.pool)
                .await?
                .map(|row| row.try_get(0))
                .transpose()?;
        let exists = stored.is_some();
        let hash = stored.unwrap_or_else(|| self.dummy_hash.as_ref().clone());
        let password = password.to_string();
        let _permit = self.verify_permits.acquire().await?;
        let ok = tokio::task::spawn_blocking(move || verify_password(&password, &hash)).await?;
        Ok(exists && ok)
    }

    pub async fn user_exists(&self, username: &str) -> Result<bool, anyhow::Error> {
        Ok(sqlx::query("SELECT 1 FROM users WHERE username = ?")
            .bind(username)
            .fetch_optional(&self.pool)
            .await?
            .is_some())
    }

    pub async fn create_session(&self, username: &str) -> Result<NewSession, anyhow::Error> {
        let token = random_string(32);
        let csrf_token = random_string(32);
        let now = now_secs();
        sqlx::query(
            "INSERT INTO sessions (id_hash, username, csrf_token, created_at, last_seen) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(sha256_hex(&token))
        .bind(username)
        .bind(&csrf_token)
        .bind(now)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(NewSession {
            token,
            csrf_token,
            expires_at: self.expiry(now, now),
        })
    }

    /// Opens a session from `ip` (and browser `user_agent`). When the user is
    /// limited to N addresses at a time, sessions from the addresses used
    /// least recently are ended; returns how many were.
    pub async fn create_session_from(
        &self,
        username: &str,
        ip: &str,
        user_agent: &str,
    ) -> Result<(NewSession, usize), anyhow::Error> {
        let token = random_string(32);
        let csrf_token = random_string(32);
        let now = now_secs();
        sqlx::query(
            "INSERT INTO sessions (id_hash, username, csrf_token, created_at, last_seen, ip, user_agent) VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(sha256_hex(&token))
        .bind(username)
        .bind(&csrf_token)
        .bind(now)
        .bind(now)
        .bind(ip)
        .bind(user_agent.chars().take(200).collect::<String>())
        .execute(&self.pool)
        .await?;
        let evicted = self.enforce_max_ips(username, ip).await?;
        Ok((
            NewSession {
                token,
                csrf_token,
                expires_at: self.expiry(now, now),
            },
            evicted,
        ))
    }

    /// Keeps sessions from the `max_ips` most recently active addresses
    /// (always including `newest_ip`) and ends the rest.
    async fn enforce_max_ips(
        &self,
        username: &str,
        newest_ip: &str,
    ) -> Result<usize, anyhow::Error> {
        let Some(limit) = sqlx::query("SELECT max_ips FROM users WHERE username = ?")
            .bind(username)
            .fetch_optional(&self.pool)
            .await?
            .map(|r| r.try_get::<Option<i64>, _>(0))
            .transpose()?
            .flatten()
            .filter(|n| *n > 0)
        else {
            return Ok(0);
        };
        let rows = sqlx::query(
            "SELECT id_hash, ip FROM sessions WHERE username = ? ORDER BY last_seen DESC, created_at DESC",
        )
        .bind(username)
        .fetch_all(&self.pool)
        .await?;
        let mut kept: Vec<String> = vec![newest_ip.to_string()];
        let mut ended = Vec::new();
        for row in &rows {
            let (id_hash, ip): (String, String) = (row.try_get(0)?, row.try_get(1)?);
            if kept.contains(&ip) {
                continue;
            }
            if (kept.len() as i64) < limit {
                kept.push(ip);
            } else {
                ended.push(id_hash);
            }
        }
        let now = now_secs();
        for id_hash in &ended {
            sqlx::query("DELETE FROM sessions WHERE id_hash = ?")
                .bind(id_hash)
                .execute(&self.pool)
                .await?;
            sqlx::query("INSERT OR REPLACE INTO replaced_sessions (id_hash, at) VALUES (?, ?)")
                .bind(id_hash)
                .bind(now)
                .execute(&self.pool)
                .await?;
        }
        sqlx::query("DELETE FROM replaced_sessions WHERE at < ?")
            .bind(now - 86_400)
            .execute(&self.pool)
            .await?;
        Ok(ended.len())
    }

    /// Whether this cookie belonged to a session that was ended because the
    /// user signed in from too many addresses.
    pub async fn was_replaced(&self, token: &str) -> Result<bool, anyhow::Error> {
        Ok(
            sqlx::query("SELECT 1 FROM replaced_sessions WHERE id_hash = ?")
                .bind(sha256_hex(token))
                .fetch_optional(&self.pool)
                .await?
                .is_some(),
        )
    }

    /// The user's sign-in rules.
    pub async fn user_rules(&self, username: &str) -> Result<UserRules, anyhow::Error> {
        let max_ips = sqlx::query("SELECT max_ips FROM users WHERE username = ?")
            .bind(username)
            .fetch_optional(&self.pool)
            .await?
            .map(|r| r.try_get::<Option<i64>, _>(0))
            .transpose()?
            .flatten()
            .map(|n| n as u32);
        let allowed_ips =
            sqlx::query("SELECT cidr FROM user_allowed_ips WHERE username = ? ORDER BY cidr")
                .bind(username)
                .fetch_all(&self.pool)
                .await?
                .iter()
                .map(|r| r.try_get::<String, _>(0))
                .collect::<Result<_, _>>()?;
        Ok(UserRules {
            allowed_ips,
            max_ips,
        })
    }

    /// Replaces the user's rules. `Err(message)` when an address is malformed or
    /// the user doesn't exist.
    pub async fn set_user_rules(
        &self,
        username: &str,
        allowed_ips: &[String],
        max_ips: Option<u32>,
    ) -> Result<Result<(), String>, anyhow::Error> {
        if !self.user_exists(username).await? {
            return Ok(Err(format!("No user '{username}'")));
        }
        if max_ips == Some(0) {
            return Ok(Err("The number of addresses must be at least 1".into()));
        }
        let mut cleaned = Vec::new();
        for entry in allowed_ips {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            if let Err(e) = entry.parse::<aegis_types::net::IpCidr>() {
                return Ok(Err(e));
            }
            if !cleaned.iter().any(|c| c == entry) {
                cleaned.push(entry.to_string());
            }
        }
        let mut tx = self.pool.begin().await?;
        sqlx::query("UPDATE users SET max_ips = ? WHERE username = ?")
            .bind(max_ips.map(i64::from))
            .bind(username)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM user_allowed_ips WHERE username = ?")
            .bind(username)
            .execute(&mut *tx)
            .await?;
        for cidr in &cleaned {
            sqlx::query("INSERT INTO user_allowed_ips (username, cidr) VALUES (?, ?)")
                .bind(username)
                .bind(cidr)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(Ok(()))
    }

    /// Switches both rules off (the `admin clear-access` recovery command).
    pub async fn clear_user_rules(&self, username: &str) -> Result<bool, anyhow::Error> {
        Ok(self.set_user_rules(username, &[], None).await?.is_ok())
    }

    /// Whether `ip` may be used by this user: always, unless they have an allow list.
    pub async fn ip_allowed(&self, username: &str, ip: &str) -> Result<bool, anyhow::Error> {
        let rules = self.user_rules(username).await?;
        if rules.allowed_ips.is_empty() {
            return Ok(true);
        }
        let Ok(addr) = ip.parse::<std::net::IpAddr>() else {
            return Ok(false);
        };
        Ok(rules
            .allowed_ips
            .iter()
            .filter_map(|c| c.parse::<aegis_types::net::IpCidr>().ok())
            .any(|c| c.contains(addr)))
    }

    /// The id `list_sessions` reports for the session with this cookie.
    pub fn session_id(token: &str) -> String {
        sha256_hex(token).chars().take(16).collect()
    }

    /// The user's open sessions, most recently used first.
    pub async fn list_sessions(&self, username: &str) -> Result<Vec<SessionInfo>, anyhow::Error> {
        sqlx::query(
            "SELECT id_hash, ip, user_agent, created_at, last_seen FROM sessions WHERE username = ? ORDER BY last_seen DESC",
        )
        .bind(username)
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(|r| {
            let id_hash: String = r.try_get(0)?;
            Ok(SessionInfo {
                id: id_hash.chars().take(16).collect(),
                ip: r.try_get(1)?,
                user_agent: r.try_get(2)?,
                created_at: r.try_get(3)?,
                last_seen: r.try_get(4)?,
            })
        })
        .collect()
    }

    /// Ends one of the user's sessions by the id from `list_sessions`.
    pub async fn revoke_session(&self, username: &str, id: &str) -> Result<bool, anyhow::Error> {
        if id.len() < 8 {
            return Ok(false);
        }
        let res =
            sqlx::query("DELETE FROM sessions WHERE username = ? AND substr(id_hash, 1, ?) = ?")
                .bind(username)
                .bind(id.len() as i64)
                .bind(id)
                .execute(&self.pool)
                .await?;
        Ok(res.rows_affected() > 0)
    }

    /// Ends every session of the user except the one with cookie `keep`
    /// (`None`: all of them). Returns how many were ended.
    pub async fn revoke_sessions(
        &self,
        username: &str,
        keep: Option<&str>,
    ) -> Result<u64, anyhow::Error> {
        let res = sqlx::query("DELETE FROM sessions WHERE username = ? AND id_hash != ?")
            .bind(username)
            .bind(keep.map(sha256_hex).unwrap_or_default())
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected())
    }

    fn expiry(&self, created_at: i64, last_seen: i64) -> i64 {
        (last_seen + self.config.session_idle.as_secs() as i64)
            .min(created_at + self.config.session_absolute.as_secs() as i64)
    }

    /// Looks up a live session, extending its idle timeout. Expired sessions
    /// are deleted and reported as `None`.
    pub async fn session(&self, token: &str) -> Result<Option<Session>, anyhow::Error> {
        let id_hash = sha256_hex(token);
        let Some(row) = sqlx::query(
            "SELECT s.username, s.csrf_token, s.created_at, s.last_seen, u.role
             FROM sessions s JOIN users u ON u.username = s.username WHERE s.id_hash = ?",
        )
        .bind(&id_hash)
        .fetch_optional(&self.pool)
        .await?
        else {
            return Ok(None);
        };
        let (username, csrf_token, created_at, last_seen): (String, String, i64, i64) = (
            row.try_get(0)?,
            row.try_get(1)?,
            row.try_get(2)?,
            row.try_get(3)?,
        );
        // An unknown role (e.g. from a newer version) gets the least access.
        let role = Role::parse(row.try_get::<&str, _>(4)?).unwrap_or(Role::Viewer);
        let now = now_secs();
        if now >= self.expiry(created_at, last_seen) {
            sqlx::query("DELETE FROM sessions WHERE id_hash = ?")
                .bind(&id_hash)
                .execute(&self.pool)
                .await?;
            return Ok(None);
        }
        let mut last_seen = last_seen;
        if now - last_seen >= TOUCH_INTERVAL_SECS {
            sqlx::query("UPDATE sessions SET last_seen = ? WHERE id_hash = ?")
                .bind(now)
                .bind(&id_hash)
                .execute(&self.pool)
                .await?;
            last_seen = now;
        }
        Ok(Some(Session {
            username,
            role,
            csrf_token,
            created_at,
            expires_at: self.expiry(created_at, last_seen),
        }))
    }

    // ------------------------------------------------------------------
    // Users
    // ------------------------------------------------------------------

    pub async fn list_users(&self) -> Result<Vec<UserInfo>, anyhow::Error> {
        let mut apps: std::collections::HashMap<String, Vec<String>> = Default::default();
        for row in sqlx::query("SELECT username, project_id FROM user_apps ORDER BY project_id")
            .fetch_all(&self.pool)
            .await?
        {
            apps.entry(row.try_get(0)?)
                .or_default()
                .push(row.try_get(1)?);
        }
        let owner = self.owner().await?;
        sqlx::query(
            "SELECT username, role, created_at, password_changed_at, all_apps, docker_access FROM users ORDER BY username",
        )
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(|row| {
            let username: String = row.try_get(0)?;
            let all_apps = row.try_get::<i64, _>(4)? != 0;
            Ok(UserInfo {
                apps: (!all_apps).then(|| apps.remove(&username).unwrap_or_default()),
                username,
                role: Role::parse(row.try_get::<&str, _>(1)?).unwrap_or(Role::Viewer),
                created_at: row.try_get(2)?,
                password_changed_at: row.try_get(3)?,
                docker_access: row.try_get::<i64, _>(5)? != 0,
                owner: owner.as_deref() == Some(row.try_get::<&str, _>(0)?),
            })
        })
        .collect()
    }

    /// The owner: the first admin account created.
    pub async fn owner(&self) -> Result<Option<String>, anyhow::Error> {
        Ok(sqlx::query(
            "SELECT username FROM users WHERE role = 'admin' ORDER BY created_at, rowid LIMIT 1",
        )
        .fetch_optional(&self.pool)
        .await?
        .map(|r| r.try_get(0))
        .transpose()?)
    }

    /// Whether the user may see Docker containers and their logs: the owner,
    /// or anyone the owner (or another admin) granted it.
    pub async fn has_docker_access(&self, username: &str) -> Result<bool, anyhow::Error> {
        if self.owner().await?.as_deref() == Some(username) {
            return Ok(true);
        }
        Ok(
            sqlx::query("SELECT docker_access FROM users WHERE username = ?")
                .bind(username)
                .fetch_optional(&self.pool)
                .await?
                .map(|r| r.try_get::<i64, _>(0))
                .transpose()?
                .unwrap_or(0)
                != 0,
        )
    }

    pub async fn set_docker_access(
        &self,
        username: &str,
        allowed: bool,
    ) -> Result<bool, anyhow::Error> {
        Ok(
            sqlx::query("UPDATE users SET docker_access = ? WHERE username = ?")
                .bind(i64::from(allowed))
                .bind(username)
                .execute(&self.pool)
                .await?
                .rows_affected()
                > 0,
        )
    }

    pub async fn user(&self, username: &str) -> Result<Option<UserInfo>, anyhow::Error> {
        Ok(self
            .list_users()
            .await?
            .into_iter()
            .find(|u| u.username == username))
    }

    /// Creates a user. The outer error is a database failure; the inner one
    /// says why the request was refused.
    pub async fn create_user(
        &self,
        username: &str,
        password: &str,
        role: Role,
    ) -> Result<Result<UserInfo, UserError>, anyhow::Error> {
        if let Err(m) = validate_username(username) {
            return Ok(Err(UserError::Invalid(m)));
        }
        if password.chars().count() < MIN_PASSWORD_LEN {
            return Ok(Err(UserError::Invalid(format!(
                "Password must be at least {} characters",
                MIN_PASSWORD_LEN
            ))));
        }
        let hash = hash_blocking(password.to_string()).await?;
        let now = now_rfc3339();
        let inserted = sqlx::query(
            "INSERT INTO users (username, password_hash, created_at, password_changed_at, role)
             VALUES (?, ?, ?, ?, ?) ON CONFLICT(username) DO NOTHING",
        )
        .bind(username)
        .bind(hash)
        .bind(&now)
        .bind(&now)
        .bind(role.as_str())
        .execute(&self.pool)
        .await?
        .rows_affected();
        if inserted == 0 {
            return Ok(Err(UserError::Exists));
        }
        Ok(Ok(UserInfo {
            username: username.to_string(),
            role,
            created_at: now.clone(),
            password_changed_at: now,
            apps: None,
            docker_access: false,
            owner: false,
        }))
    }

    /// Changes a user's role; their sessions continue with the new role.
    /// Refuses to demote the last admin.
    pub async fn set_role(
        &self,
        username: &str,
        role: Role,
    ) -> Result<Result<(), UserError>, anyhow::Error> {
        // One statement, so two concurrent demotions can't both pass the check.
        let changed = sqlx::query(
            "UPDATE users SET role = ?1 WHERE username = ?2
             AND (?1 = 'admin' OR role != 'admin'
                  OR (SELECT COUNT(*) FROM users WHERE role = 'admin') > 1)",
        )
        .bind(role.as_str())
        .bind(username)
        .execute(&self.pool)
        .await?
        .rows_affected();
        if changed == 1 {
            return Ok(Ok(()));
        }
        Ok(Err(if self.user_exists(username).await? {
            UserError::LastAdmin
        } else {
            UserError::NotFound
        }))
    }

    /// Deletes a user and ends their sessions. Refuses to delete the last admin.
    pub async fn delete_user(
        &self,
        username: &str,
    ) -> Result<Result<(), UserError>, anyhow::Error> {
        let deleted = sqlx::query(
            "DELETE FROM users WHERE username = ?1
             AND (role != 'admin' OR (SELECT COUNT(*) FROM users WHERE role = 'admin') > 1)",
        )
        .bind(username)
        .execute(&self.pool)
        .await?
        .rows_affected();
        if deleted == 0 {
            return Ok(Err(if self.user_exists(username).await? {
                UserError::LastAdmin
            } else {
                UserError::NotFound
            }));
        }
        sqlx::query("DELETE FROM sessions WHERE username = ?")
            .bind(username)
            .execute(&self.pool)
            .await?;
        sqlx::query("DELETE FROM server_grants WHERE username = ?")
            .bind(username)
            .execute(&self.pool)
            .await?;
        sqlx::query("DELETE FROM user_apps WHERE username = ?")
            .bind(username)
            .execute(&self.pool)
            .await?;
        Ok(Ok(()))
    }

    pub async fn delete_session(&self, token: &str) -> Result<(), anyhow::Error> {
        sqlx::query("DELETE FROM sessions WHERE id_hash = ?")
            .bind(sha256_hex(token))
            .execute(&self.pool)
            .await?;
        sqlx::query("DELETE FROM session_unlocks WHERE id_hash = ?")
            .bind(sha256_hex(token))
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Removes expired sessions; returns how many were removed.
    pub async fn purge_expired_sessions(&self) -> Result<u64, anyhow::Error> {
        let now = now_secs();
        let res =
            sqlx::query("DELETE FROM sessions WHERE last_seen + ? <= ? OR created_at + ? <= ?")
                .bind(self.config.session_idle.as_secs() as i64)
                .bind(now)
                .bind(self.config.session_absolute.as_secs() as i64)
                .bind(now)
                .execute(&self.pool)
                .await?;
        sqlx::query(
            "DELETE FROM session_unlocks WHERE id_hash NOT IN (SELECT id_hash FROM sessions)",
        )
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected())
    }

    /// Another server this hub manages.
    pub async fn add_server(
        &self,
        name: &str,
        url: &str,
        pin: Option<&str>,
    ) -> Result<ServerRecord, anyhow::Error> {
        let name = name.trim();
        if name.is_empty() || name.len() > 64 || name.chars().any(|c| c.is_control() || c == '/') {
            anyhow::bail!("A server name is 1-64 characters without slashes");
        }
        let record = ServerRecord {
            id: aegis_types::EventId::new().to_string(),
            name: name.to_string(),
            url: url.trim().trim_end_matches('/').to_string(),
            pin: pin
                .map(|p| p.trim().to_ascii_lowercase())
                .filter(|p| !p.is_empty()),
            created_at: now_rfc3339(),
        };
        let res = sqlx::query(
            "INSERT INTO servers (id, name, url, pin, created_at) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(&record.id)
        .bind(&record.name)
        .bind(&record.url)
        .bind(&record.pin)
        .bind(&record.created_at)
        .execute(&self.pool)
        .await;
        match res {
            Ok(_) => Ok(record),
            Err(e) if e.to_string().contains("UNIQUE") => {
                anyhow::bail!("A server named '{}' already exists", record.name)
            }
            Err(e) => Err(e.into()),
        }
    }

    pub async fn list_servers(&self) -> Result<Vec<ServerRecord>, anyhow::Error> {
        let rows = sqlx::query("SELECT id, name, url, pin, created_at FROM servers ORDER BY name")
            .fetch_all(&self.pool)
            .await?;
        rows.iter()
            .map(|row| {
                Ok(ServerRecord {
                    id: row.try_get("id")?,
                    name: row.try_get("name")?,
                    url: row.try_get("url")?,
                    pin: row.try_get("pin")?,
                    created_at: row.try_get("created_at")?,
                })
            })
            .collect()
    }

    /// By id or name.
    pub async fn get_server(&self, key: &str) -> Result<Option<ServerRecord>, anyhow::Error> {
        Ok(self
            .list_servers()
            .await?
            .into_iter()
            .find(|s| s.id == key || s.name == key))
    }

    pub async fn server_grants(&self, username: &str) -> Result<Vec<ServerGrant>, anyhow::Error> {
        let rows = sqlx::query(
            "SELECT server_id, role, apps FROM server_grants WHERE username = ? ORDER BY server_id",
        )
        .bind(username)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::new();
        for row in &rows {
            let role: String = row.try_get("role")?;
            let apps: Option<String> = row.try_get("apps")?;
            let Some(role) = Role::parse(&role) else {
                continue;
            };
            out.push(ServerGrant {
                server_id: row.try_get("server_id")?,
                role,
                apps: match apps {
                    Some(json) => Some(serde_json::from_str(&json)?),
                    None => None,
                },
            });
        }
        Ok(out)
    }

    pub async fn server_grant(
        &self,
        username: &str,
        server_id: &str,
    ) -> Result<Option<ServerGrant>, anyhow::Error> {
        Ok(self
            .server_grants(username)
            .await?
            .into_iter()
            .find(|g| g.server_id == server_id))
    }

    /// Replaces every grant of a user. Returns false if the user doesn't exist.
    pub async fn set_server_grants(
        &self,
        username: &str,
        grants: &[ServerGrant],
    ) -> Result<bool, anyhow::Error> {
        if !self.user_exists(username).await? {
            return Ok(false);
        }
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM server_grants WHERE username = ?")
            .bind(username)
            .execute(&mut *tx)
            .await?;
        for g in grants {
            sqlx::query(
                "INSERT OR REPLACE INTO server_grants (username, server_id, role, apps) VALUES (?, ?, ?, ?)",
            )
            .bind(username)
            .bind(&g.server_id)
            .bind(g.role.as_str())
            .bind(g.apps.as_ref().map(serde_json::to_string).transpose()?)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Returns false if there is no such server.
    pub async fn remove_server(&self, id: &str) -> Result<bool, anyhow::Error> {
        sqlx::query("DELETE FROM server_grants WHERE server_id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        let res = sqlx::query("DELETE FROM servers WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn create_token(
        &self,
        name: &str,
        scope: TokenScope,
    ) -> Result<NewToken, anyhow::Error> {
        let name = name.trim();
        if name.is_empty() || name.len() > 64 {
            anyhow::bail!("Token name must be 1-64 characters");
        }
        let id = aegis_types::EventId::new().to_string();
        let token = format!("{}{}", TOKEN_PREFIX, random_string(32));
        let created_at = now_rfc3339();
        sqlx::query(
            "INSERT INTO api_tokens (id, name, token_hash, scope, created_at) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(name)
        .bind(sha256_hex(&token))
        .bind(scope.as_str())
        .bind(&created_at)
        .execute(&self.pool)
        .await?;
        Ok(NewToken {
            info: TokenInfo {
                id,
                name: name.to_string(),
                scope,
                created_at,
                last_used_at: None,
                revoked: false,
            },
            token,
        })
    }

    fn token_from_row(row: &sqlx::sqlite::SqliteRow) -> Result<TokenInfo, anyhow::Error> {
        let scope: String = row.try_get("scope")?;
        Ok(TokenInfo {
            id: row.try_get("id")?,
            name: row.try_get("name")?,
            scope: TokenScope::parse(&scope).unwrap_or(TokenScope::Read),
            created_at: row.try_get("created_at")?,
            last_used_at: row.try_get("last_used_at")?,
            revoked: row.try_get::<Option<String>, _>("revoked_at")?.is_some(),
        })
    }

    pub async fn list_tokens(&self) -> Result<Vec<TokenInfo>, anyhow::Error> {
        let rows = sqlx::query(
            "SELECT id, name, scope, created_at, last_used_at, revoked_at FROM api_tokens ORDER BY created_at",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(Self::token_from_row).collect()
    }

    /// Returns false if no active token has this id.
    pub async fn revoke_token(&self, id: &str) -> Result<bool, anyhow::Error> {
        let res =
            sqlx::query("UPDATE api_tokens SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL")
                .bind(now_rfc3339())
                .bind(id)
                .execute(&self.pool)
                .await?;
        Ok(res.rows_affected() > 0)
    }

    /// The active token matching `token`, if any.
    pub async fn authenticate_token(
        &self,
        token: &str,
    ) -> Result<Option<TokenInfo>, anyhow::Error> {
        if !token.starts_with(TOKEN_PREFIX) {
            return Ok(None);
        }
        let hash = sha256_hex(token);
        let Some(row) = sqlx::query(
            "SELECT id, name, scope, created_at, last_used_at, revoked_at FROM api_tokens WHERE token_hash = ? AND revoked_at IS NULL",
        )
        .bind(&hash)
        .fetch_optional(&self.pool)
        .await?
        else {
            return Ok(None);
        };
        let info = Self::token_from_row(&row)?;
        sqlx::query("UPDATE api_tokens SET last_used_at = ? WHERE id = ?")
            .bind(now_rfc3339())
            .bind(&info.id)
            .execute(&self.pool)
            .await?;
        Ok(Some(info))
    }

    // ------------------------------------------------------------------
    // App access and hidden apps
    // ------------------------------------------------------------------

    /// Limits a user to `apps` (project ids), or to every app with `None`.
    /// Returns false when the user doesn't exist.
    pub async fn set_user_apps(
        &self,
        username: &str,
        apps: Option<&[String]>,
    ) -> Result<bool, anyhow::Error> {
        let mut tx = self.pool.begin().await?;
        let changed = sqlx::query("UPDATE users SET all_apps = ? WHERE username = ?")
            .bind(i64::from(apps.is_none()))
            .bind(username)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        if changed == 0 {
            return Ok(false);
        }
        sqlx::query("DELETE FROM user_apps WHERE username = ?")
            .bind(username)
            .execute(&mut *tx)
            .await?;
        for id in apps.unwrap_or_default() {
            sqlx::query("INSERT OR IGNORE INTO user_apps (username, project_id) VALUES (?, ?)")
                .bind(username)
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    /// What a signed-in user (and, for hidden apps, this session) may see.
    /// Admins are never limited to a list.
    pub async fn visibility(
        &self,
        username: &str,
        role: Role,
        session_token: &str,
    ) -> Result<Visibility, anyhow::Error> {
        let allowed = if role == Role::Admin {
            None
        } else {
            let all_apps = sqlx::query("SELECT all_apps FROM users WHERE username = ?")
                .bind(username)
                .fetch_optional(&self.pool)
                .await?
                .map(|row| row.try_get::<i64, _>(0))
                .transpose()?
                .unwrap_or(1)
                != 0;
            if all_apps {
                None
            } else {
                let rows = sqlx::query("SELECT project_id FROM user_apps WHERE username = ?")
                    .bind(username)
                    .fetch_all(&self.pool)
                    .await?;
                Some(
                    rows.iter()
                        .map(|r| r.try_get::<String, _>(0))
                        .collect::<Result<_, _>>()?,
                )
            }
        };
        let protected: std::collections::HashSet<String> =
            sqlx::query("SELECT project_id FROM app_locks")
                .fetch_all(&self.pool)
                .await?
                .iter()
                .map(|r| r.try_get::<String, _>(0))
                .collect::<Result<_, _>>()?;
        let mut locked = protected.clone();
        if !locked.is_empty() {
            for row in sqlx::query("SELECT project_id FROM session_unlocks WHERE id_hash = ?")
                .bind(sha256_hex(session_token))
                .fetch_all(&self.pool)
                .await?
            {
                locked.remove(&row.try_get::<String, _>(0)?);
            }
        }
        Ok(Visibility {
            allowed,
            locked,
            protected,
        })
    }

    /// Hides an app behind a password (replacing an earlier one).
    pub async fn set_app_lock(
        &self,
        project_id: &str,
        password: &str,
    ) -> Result<Result<(), String>, anyhow::Error> {
        if password.chars().count() < MIN_PASSWORD_LEN {
            return Ok(Err(format!(
                "The hide password must be at least {} characters",
                MIN_PASSWORD_LEN
            )));
        }
        let hash = hash_blocking(password.to_string()).await?;
        sqlx::query(
            "INSERT INTO app_locks (project_id, password_hash, created_at) VALUES (?, ?, ?)
             ON CONFLICT(project_id) DO UPDATE SET password_hash = excluded.password_hash, created_at = excluded.created_at",
        )
        .bind(project_id)
        .bind(hash)
        .bind(now_rfc3339())
        .execute(&self.pool)
        .await?;
        // A new password ends every earlier unlock.
        sqlx::query("DELETE FROM session_unlocks WHERE project_id = ?")
            .bind(project_id)
            .execute(&self.pool)
            .await?;
        Ok(Ok(()))
    }

    /// Stops hiding an app.
    pub async fn remove_app_lock(&self, project_id: &str) -> Result<(), anyhow::Error> {
        sqlx::query("DELETE FROM app_locks WHERE project_id = ?")
            .bind(project_id)
            .execute(&self.pool)
            .await?;
        sqlx::query("DELETE FROM session_unlocks WHERE project_id = ?")
            .bind(project_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Checks an app's hide password in constant-ish time. `None` (no such
    /// app, or it isn't hidden) is checked against a dummy hash so the
    /// answer doesn't reveal which apps exist or are hidden.
    pub async fn verify_app_lock(
        &self,
        project_id: Option<&str>,
        password: &str,
    ) -> Result<bool, anyhow::Error> {
        let stored: Option<String> = match project_id {
            Some(id) => sqlx::query("SELECT password_hash FROM app_locks WHERE project_id = ?")
                .bind(id)
                .fetch_optional(&self.pool)
                .await?
                .map(|row| row.try_get(0))
                .transpose()?,
            None => None,
        };
        let exists = stored.is_some();
        let hash = stored.unwrap_or_else(|| self.dummy_hash.as_ref().clone());
        let password = password.to_string();
        let _permit = self.verify_permits.acquire().await?;
        let ok = tokio::task::spawn_blocking(move || verify_password(&password, &hash)).await?;
        Ok(exists && ok)
    }

    /// Lets this session see an unlocked app until it ends.
    pub async fn unlock_app(
        &self,
        session_token: &str,
        project_id: &str,
    ) -> Result<(), anyhow::Error> {
        sqlx::query("INSERT OR IGNORE INTO session_unlocks (id_hash, project_id) VALUES (?, ?)")
            .bind(sha256_hex(session_token))
            .bind(project_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Hides an unlocked app again for this session.
    pub async fn relock_app(
        &self,
        session_token: &str,
        project_id: &str,
    ) -> Result<(), anyhow::Error> {
        sqlx::query("DELETE FROM session_unlocks WHERE id_hash = ? AND project_id = ?")
            .bind(sha256_hex(session_token))
            .bind(project_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// A run-time switch or value set by an admin (see the `settings` table).
    pub async fn setting(&self, key: &str) -> Result<Option<String>, anyhow::Error> {
        Ok(sqlx::query("SELECT value FROM settings WHERE key = ?")
            .bind(key)
            .fetch_optional(&self.pool)
            .await?
            .map(|row| row.try_get(0))
            .transpose()?)
    }

    pub async fn set_setting(&self, key: &str, value: &str) -> Result<(), anyhow::Error> {
        sqlx::query(
            "INSERT INTO settings (key, value) VALUES (?, ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(key)
        .bind(value)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Forgets everything about a deleted app: its hide password, unlocks
    /// and places in users' app lists.
    pub async fn forget_project(&self, project_id: &str) -> Result<(), anyhow::Error> {
        for sql in [
            "DELETE FROM app_locks WHERE project_id = ?",
            "DELETE FROM session_unlocks WHERE project_id = ?",
            "DELETE FROM user_apps WHERE project_id = ?",
        ] {
            sqlx::query(sql)
                .bind(project_id)
                .execute(&self.pool)
                .await?;
        }
        Ok(())
    }

    pub async fn webhook_secret(&self, project_id: &str) -> Result<Option<String>, anyhow::Error> {
        Ok(
            sqlx::query("SELECT secret FROM webhook_secrets WHERE project_id = ?")
                .bind(project_id)
                .fetch_optional(&self.pool)
                .await?
                .map(|row| row.try_get(0))
                .transpose()?,
        )
    }

    /// Deletes a webhook secret (e.g. of a deleted group).
    pub async fn delete_webhook_secret(&self, key: &str) -> Result<(), anyhow::Error> {
        sqlx::query("DELETE FROM webhook_secrets WHERE project_id = ?")
            .bind(key)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Creates or replaces a project's webhook secret and returns it.
    pub async fn rotate_webhook_secret(&self, project_id: &str) -> Result<String, anyhow::Error> {
        let secret = random_string(32);
        sqlx::query(
            "INSERT INTO webhook_secrets (project_id, secret, created_at) VALUES (?, ?, ?)
             ON CONFLICT(project_id) DO UPDATE SET secret = excluded.secret, created_at = excluded.created_at",
        )
        .bind(project_id)
        .bind(&secret)
        .bind(now_rfc3339())
        .execute(&self.pool)
        .await?;
        Ok(secret)
    }
}

async fn hash_blocking(password: String) -> Result<String, anyhow::Error> {
    tokio::task::spawn_blocking(move || hash_password(&password)).await?
}

/// Throttles password guessing: after `max_failures` failed logins for a
/// key (client address or username) within `window`, that key is locked
/// out for `lockout`.
pub struct LoginLimiter {
    max_failures: usize,
    window: Duration,
    lockout: Duration,
    state: Mutex<HashMap<String, KeyState>>,
}

#[derive(Default)]
struct KeyState {
    failures: VecDeque<Instant>,
    locked_until: Option<Instant>,
}

impl Default for LoginLimiter {
    fn default() -> Self {
        Self::new(
            5,
            Duration::from_secs(15 * 60),
            Duration::from_secs(15 * 60),
        )
    }
}

impl LoginLimiter {
    pub fn new(max_failures: usize, window: Duration, lockout: Duration) -> Self {
        Self {
            max_failures,
            window,
            lockout,
            state: Mutex::new(HashMap::new()),
        }
    }

    /// `Err(retry_after)` if any key is locked out.
    pub fn check(&self, keys: &[String]) -> Result<(), Duration> {
        let now = Instant::now();
        let state = self.state.lock().unwrap();
        let wait = keys
            .iter()
            .filter_map(|k| state.get(k)?.locked_until)
            .filter(|until| *until > now)
            .map(|until| until - now)
            .max();
        match wait {
            Some(wait) => Err(wait),
            None => Ok(()),
        }
    }

    /// Counts an attempt for `key` before it is checked, atomically with the
    /// lockout test, so parallel attempts can't all slip through. Returns
    /// `Err(retry_after)` if the key is locked out (nothing is counted).
    pub fn try_begin(&self, key: &str) -> Result<(), Duration> {
        let now = Instant::now();
        let mut state = self.state.lock().unwrap();
        // Bound memory under a flood of distinct keys.
        if state.len() > 10_000 {
            state.retain(|_, s| s.locked_until.is_some_and(|u| u > now));
        }
        let entry = state.entry(key.to_string()).or_default();
        if let Some(until) = entry.locked_until.filter(|until| *until > now) {
            return Err(until - now);
        }
        while entry
            .failures
            .front()
            .is_some_and(|t| now.duration_since(*t) > self.window)
        {
            entry.failures.pop_front();
        }
        entry.failures.push_back(now);
        if entry.failures.len() >= self.max_failures {
            entry.locked_until = Some(now + self.lockout);
            entry.failures.clear();
        }
        Ok(())
    }

    pub fn record_failure(&self, keys: &[String]) {
        for key in keys {
            let _ = self.try_begin(key);
        }
    }

    pub fn record_success(&self, keys: &[String]) {
        let mut state = self.state.lock().unwrap();
        for key in keys {
            state.remove(key);
        }
    }
}

/// Login throttling with separate limits per client address and per
/// username. The per-username limit is deliberately higher, so a single
/// attacker can't lock the real admin out as easily, while guessing a
/// random password stays hopeless either way.
pub struct LoginThrottle {
    pub by_client: LoginLimiter,
    pub by_user: LoginLimiter,
}

impl Default for LoginThrottle {
    fn default() -> Self {
        let window = Duration::from_secs(15 * 60);
        Self {
            by_client: LoginLimiter::new(5, window, window),
            by_user: LoginLimiter::new(20, window, window),
        }
    }
}

impl LoginThrottle {
    /// Reserves a sign-in attempt for this client and username. Call before
    /// checking the password and [`LoginThrottle::record_success`] after a
    /// correct one; a failed attempt simply stays counted.
    /// `Err(retry_after)` when either is locked out.
    pub fn begin(&self, client: &str, username: &str) -> Result<(), Duration> {
        self.by_client.try_begin(client)?;
        self.by_user.try_begin(&username.to_lowercase())
    }

    pub fn record_success(&self, client: &str, username: &str) {
        self.by_client.record_success(&[client.to_string()]);
        self.by_user.record_success(&[username.to_lowercase()]);
    }
}

/// Constant-time string comparison (for CSRF tokens and signatures).
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    use subtle::ConstantTimeEq;
    a.len() == b.len() && bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

#[cfg(test)]
mod role_tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    async fn store() -> AuthStore {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("../event_store/migrations")
            .run(&pool)
            .await
            .unwrap();
        AuthStore::new(pool, AuthConfig::default()).unwrap()
    }

    #[tokio::test]
    async fn sign_in_rules_limit_addresses_and_allow_lists() {
        let auth = store().await;
        auth.bootstrap_admin().await.unwrap().unwrap();
        auth.create_user("ana", "long-enough-password", Role::Viewer)
            .await
            .unwrap()
            .unwrap();

        // Off by default: any number of addresses, from anywhere.
        let (a, ended) = auth
            .create_session_from("ana", "1.1.1.1", "x")
            .await
            .unwrap();
        assert_eq!(ended, 0);
        assert!(auth.ip_allowed("ana", "9.9.9.9").await.unwrap());
        let (_b, ended) = auth
            .create_session_from("ana", "2.2.2.2", "x")
            .await
            .unwrap();
        assert_eq!(ended, 0);

        // One address at a time: the newest sign-in ends the others, and the
        // old cookie can be told apart from one that never existed.
        auth.set_user_rules("ana", &[], Some(1))
            .await
            .unwrap()
            .unwrap();
        let (c, ended) = auth
            .create_session_from("ana", "3.3.3.3", "x")
            .await
            .unwrap();
        assert_eq!(ended, 2);
        assert!(auth.session(&a.token).await.unwrap().is_none());
        assert!(auth.was_replaced(&a.token).await.unwrap());
        assert!(!auth.was_replaced("never-existed").await.unwrap());
        assert!(auth.session(&c.token).await.unwrap().is_some());
        // The same address twice counts once.
        let (_d, ended) = auth
            .create_session_from("ana", "3.3.3.3", "y")
            .await
            .unwrap();
        assert_eq!(ended, 0);
        assert_eq!(auth.list_sessions("ana").await.unwrap().len(), 2);

        // An allow list takes single addresses and ranges, and refuses nonsense.
        auth.set_user_rules("ana", &["10.0.0.0/8".into(), "203.0.113.7".into()], None)
            .await
            .unwrap()
            .unwrap();
        assert!(auth.ip_allowed("ana", "10.4.5.6").await.unwrap());
        assert!(auth.ip_allowed("ana", "203.0.113.7").await.unwrap());
        assert!(!auth.ip_allowed("ana", "203.0.113.8").await.unwrap());
        assert!(!auth.ip_allowed("ana", "unknown").await.unwrap());
        assert!(auth
            .set_user_rules("ana", &["example.com".into()], None)
            .await
            .unwrap()
            .is_err());
        assert!(auth.clear_user_rules("ana").await.unwrap());
        assert!(auth.ip_allowed("ana", "203.0.113.8").await.unwrap());
        assert_eq!(auth.user_rules("ana").await.unwrap(), UserRules::default());
    }

    #[tokio::test]
    async fn users_roles_and_the_last_admin() {
        let auth = store().await;
        auth.bootstrap_admin().await.unwrap().unwrap();
        assert_eq!(
            auth.user(ADMIN_USER).await.unwrap().unwrap().role,
            Role::Admin
        );

        let pw = "long-enough-password";
        let ana = auth
            .create_user("ana", pw, Role::Deployer)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ana.role, Role::Deployer);
        assert_eq!(
            auth.create_user("ana", pw, Role::Viewer).await.unwrap(),
            Err(UserError::Exists)
        );
        assert!(matches!(
            auth.create_user("Bad Name", pw, Role::Viewer)
                .await
                .unwrap(),
            Err(UserError::Invalid(_))
        ));
        assert!(matches!(
            auth.create_user("bob", "short", Role::Viewer)
                .await
                .unwrap(),
            Err(UserError::Invalid(_))
        ));

        // Sessions carry the current role, including after a change.
        assert!(auth.verify_login("ana", pw).await.unwrap());
        let session = auth.create_session("ana").await.unwrap();
        assert_eq!(
            auth.session(&session.token).await.unwrap().unwrap().role,
            Role::Deployer
        );
        auth.set_role("ana", Role::Viewer).await.unwrap().unwrap();
        assert_eq!(
            auth.session(&session.token).await.unwrap().unwrap().role,
            Role::Viewer
        );

        // The only admin can't be demoted or deleted...
        assert_eq!(
            auth.set_role(ADMIN_USER, Role::Viewer).await.unwrap(),
            Err(UserError::LastAdmin)
        );
        assert_eq!(
            auth.delete_user(ADMIN_USER).await.unwrap(),
            Err(UserError::LastAdmin)
        );
        // ...until there is another one.
        auth.set_role("ana", Role::Admin).await.unwrap().unwrap();
        auth.set_role(ADMIN_USER, Role::Viewer)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            auth.set_role("nobody", Role::Admin).await.unwrap(),
            Err(UserError::NotFound)
        );

        auth.delete_user(ADMIN_USER).await.unwrap().unwrap();
        assert_eq!(
            auth.delete_user(ADMIN_USER).await.unwrap(),
            Err(UserError::NotFound)
        );
        let names: Vec<_> = auth
            .list_users()
            .await
            .unwrap()
            .into_iter()
            .map(|u| u.username)
            .collect();
        assert_eq!(names, vec!["ana"]);
        // ana is now the last admin.
        assert_eq!(
            auth.delete_user("ana").await.unwrap(),
            Err(UserError::LastAdmin)
        );

        // Deleting a user ends their sessions.
        auth.create_user("eve", pw, Role::Viewer)
            .await
            .unwrap()
            .unwrap();
        let eve = auth.create_session("eve").await.unwrap();
        auth.delete_user("eve").await.unwrap().unwrap();
        assert!(auth.session(&eve.token).await.unwrap().is_none());
    }

    #[test]
    fn usernames_and_roles_parse() {
        for ok in ["a", "ana", "ci-bot", "j.doe_2"] {
            assert!(validate_username(ok).is_ok(), "{ok}");
        }
        for bad in ["", "Ana", "-x", "a b", "a/b", &"a".repeat(65)] {
            assert!(validate_username(bad).is_err(), "{bad}");
        }
        for role in Role::ALL {
            assert_eq!(Role::parse(role.as_str()), Some(role));
        }
        assert!(Role::Admin > Role::Deployer && Role::Deployer > Role::Viewer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    async fn store(config: AuthConfig) -> AuthStore {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        aegis_event_store::EventStore::initialize_db(&pool)
            .await
            .unwrap();
        AuthStore::new(pool, config).unwrap()
    }

    #[tokio::test]
    async fn test_bootstrap_login_and_password_change() {
        let auth = store(AuthConfig::default()).await;
        assert!(!auth.has_users().await.unwrap());
        let password = auth.bootstrap_admin().await.unwrap().unwrap();
        assert!(password.len() >= 20);
        assert!(auth.bootstrap_admin().await.unwrap().is_none(), "only once");

        assert!(auth.verify_login(ADMIN_USER, &password).await.unwrap());
        assert!(!auth
            .verify_login(ADMIN_USER, "wrong-password")
            .await
            .unwrap());
        assert!(!auth.verify_login("nobody", &password).await.unwrap());

        // The hash is Argon2id, never the plaintext.
        let row = sqlx::query("SELECT password_hash FROM users")
            .fetch_one(&auth.pool)
            .await
            .unwrap();
        let stored: String = row.get(0);
        assert!(stored.starts_with("$argon2id$"));
        assert!(!stored.contains(&password));

        let session = auth.create_session(ADMIN_USER).await.unwrap();
        assert!(auth.session(&session.token).await.unwrap().is_some());
        assert!(auth.set_password(ADMIN_USER, "short").await.is_err());
        auth.set_password(ADMIN_USER, "a-much-longer-password")
            .await
            .unwrap();
        assert!(
            auth.session(&session.token).await.unwrap().is_none(),
            "password change ends sessions"
        );
        assert!(auth
            .verify_login(ADMIN_USER, "a-much-longer-password")
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn test_sessions_are_hashed_and_expire() {
        let auth = store(AuthConfig {
            session_idle: Duration::from_secs(1),
            session_absolute: Duration::from_secs(60),
        })
        .await;
        auth.set_password(ADMIN_USER, "correct-horse-battery")
            .await
            .unwrap();
        let s = auth.create_session(ADMIN_USER).await.unwrap();
        let found = auth.session(&s.token).await.unwrap().unwrap();
        assert_eq!(found.username, ADMIN_USER);
        assert_eq!(found.csrf_token, s.csrf_token);
        let stored: String = sqlx::query("SELECT id_hash FROM sessions")
            .fetch_one(&auth.pool)
            .await
            .unwrap()
            .get(0);
        assert_eq!(stored, sha256_hex(&s.token));
        assert!(auth.session("not-a-session").await.unwrap().is_none());

        tokio::time::sleep(Duration::from_millis(2100)).await;
        assert!(
            auth.session(&s.token).await.unwrap().is_none(),
            "idle expiry"
        );

        let auth = store(AuthConfig {
            session_idle: Duration::from_secs(60),
            session_absolute: Duration::from_secs(1),
        })
        .await;
        auth.set_password(ADMIN_USER, "correct-horse-battery")
            .await
            .unwrap();
        let s = auth.create_session(ADMIN_USER).await.unwrap();
        tokio::time::sleep(Duration::from_millis(2100)).await;
        assert!(
            auth.session(&s.token).await.unwrap().is_none(),
            "absolute expiry"
        );

        let s2 = auth.create_session(ADMIN_USER).await.unwrap();
        auth.delete_session(&s2.token).await.unwrap();
        assert!(auth.session(&s2.token).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_api_tokens_and_webhook_secrets() {
        let auth = store(AuthConfig::default()).await;
        let t = auth.create_token("ci", TokenScope::Deploy).await.unwrap();
        assert!(t.token.starts_with("aegis_"));
        let info = auth.authenticate_token(&t.token).await.unwrap().unwrap();
        assert_eq!(info.scope, TokenScope::Deploy);
        assert!(auth
            .authenticate_token("aegis_nope")
            .await
            .unwrap()
            .is_none());
        assert!(auth.authenticate_token("garbage").await.unwrap().is_none());
        assert!(auth.create_token("", TokenScope::Read).await.is_err());

        let listed = auth.list_tokens().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert!(listed[0].last_used_at.is_some());
        let raw: String = sqlx::query("SELECT token_hash FROM api_tokens")
            .fetch_one(&auth.pool)
            .await
            .unwrap()
            .get(0);
        assert_ne!(raw, t.token);

        assert!(auth.revoke_token(&t.info.id).await.unwrap());
        assert!(!auth.revoke_token(&t.info.id).await.unwrap());
        assert!(auth.authenticate_token(&t.token).await.unwrap().is_none());
        assert!(auth.list_tokens().await.unwrap()[0].revoked);

        assert!(auth.webhook_secret("p1").await.unwrap().is_none());
        let s1 = auth.rotate_webhook_secret("p1").await.unwrap();
        assert_eq!(auth.webhook_secret("p1").await.unwrap(), Some(s1.clone()));
        let s2 = auth.rotate_webhook_secret("p1").await.unwrap();
        assert_ne!(s1, s2);
    }

    #[test]
    fn test_login_limiter_locks_out_and_recovers() {
        let limiter = LoginLimiter::new(3, Duration::from_secs(60), Duration::from_millis(200));
        let keys = vec!["ip:1.2.3.4".to_string(), "user:admin".to_string()];
        for _ in 0..2 {
            limiter.record_failure(&keys);
            assert!(limiter.check(&keys).is_ok());
        }
        limiter.record_failure(&keys);
        assert!(limiter.check(&keys).is_err());
        // The username is locked from any address.
        assert!(limiter
            .check(&["ip:5.6.7.8".into(), "user:admin".into()])
            .is_err());
        std::thread::sleep(Duration::from_millis(250));
        assert!(limiter.check(&keys).is_ok());

        limiter.record_failure(&keys);
        limiter.record_success(&keys);
        limiter.record_failure(&keys);
        limiter.record_failure(&keys);
        assert!(limiter.check(&keys).is_ok(), "success resets the count");
    }

    #[test]
    fn test_throttle_separates_clients_from_usernames() {
        let t = LoginThrottle::default();
        for _ in 0..5 {
            assert!(t.begin("203.0.113.9", "admin").is_ok());
        }
        assert!(t.begin("203.0.113.9", "admin").is_err(), "attacker blocked");
        assert!(
            t.begin("198.51.100.7", "Admin").is_ok(),
            "the real admin elsewhere is not locked out by one attacker"
        );
        t.record_success("198.51.100.7", "admin");
        for i in 0..20 {
            let _ = t.begin(&format!("192.0.2.{i}"), "admin");
        }
        assert!(
            t.begin("198.51.100.7", "admin").is_err(),
            "a distributed attack still locks the username"
        );
    }

    #[test]
    fn test_parallel_attempts_cannot_exceed_the_limit() {
        let t = std::sync::Arc::new(LoginThrottle::default());
        let allowed: usize = std::thread::scope(|scope| {
            (0..50)
                .map(|_| {
                    let t = t.clone();
                    scope.spawn(move || t.begin("203.0.113.9", "admin").is_ok())
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|h| h.join().unwrap() as usize)
                .sum()
        });
        assert_eq!(allowed, 5);
    }

    #[test]
    fn test_constant_time_eq() {
        assert!(constant_time_eq("abc", "abc"));
        assert!(!constant_time_eq("abc", "abd"));
        assert!(!constant_time_eq("abc", "abcd"));
    }
}
