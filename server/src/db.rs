//! SQLite storage: connection setup, row models and queries.

use std::str::FromStr;
use std::time::Duration;

use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{FromRow, SqlitePool};

use crate::engine::{self, Condition, OverrideConfig, Status, VariantConfig, VariationConfig};
use crate::schema::{self, Schema};
use crate::stats::Counts;

pub type Db = SqlitePool;
pub type Result<T> = std::result::Result<T, sqlx::Error>;

pub async fn connect(url: &str) -> anyhow::Result<Db> {
    let options = SqliteConnectOptions::from_str(url)?
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .foreign_keys(true)
        .busy_timeout(Duration::from_secs(5))
        // Never checkpoint inside a commit. The server's writer checkpoints in
        // its own task (see `writer`); commands that only run briefly rely on
        // the checkpoint SQLite makes when the last connection closes.
        .pragma("wal_autocheckpoint", "0");
    let pool = SqlitePoolOptions::new()
        .max_connections(8)
        .connect_with(options)
        .await?;
    sqlx::migrate!("./migrations").run(&pool).await?;
    Ok(pool)
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub fn sha256_hex(input: &str) -> String {
    hex::encode(Sha256::digest(input.as_bytes()))
}

/// 32 random bytes from the OS RNG (via uuid v4), hex encoded.
pub fn random_token() -> String {
    let a = uuid::Uuid::new_v4();
    let b = uuid::Uuid::new_v4();
    format!("{}{}", a.simple(), b.simple())
}

pub fn is_unique_violation(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .is_some_and(|d| d.is_unique_violation())
}

// ---------------------------------------------------------------------------
// Users and sessions

#[derive(Debug, Clone, FromRow)]
pub struct User {
    pub id: i64,
    pub email: String,
    pub password_hash: String,
}

pub async fn count_users(db: &Db) -> Result<i64> {
    sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(db)
        .await
}

/// Create a user, or set an existing user's password. The first user of an
/// installation becomes its instance admin.
pub async fn upsert_user(db: &Db, email: &str, password_hash: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO users (email, password_hash, created_at, is_admin)
         VALUES (?1, ?2, ?3, NOT EXISTS (SELECT 1 FROM users))
         ON CONFLICT (email) DO UPDATE SET password_hash = excluded.password_hash",
    )
    .bind(email)
    .bind(password_hash)
    .bind(now_ms())
    .execute(db)
    .await?;
    Ok(())
}

pub async fn find_user_by_email(db: &Db, email: &str) -> Result<Option<User>> {
    sqlx::query_as("SELECT id, email, password_hash FROM users WHERE email = ?1")
        .bind(email)
        .fetch_optional(db)
        .await
}

pub async fn create_session(db: &Db, user_id: i64, ttl: Duration) -> Result<String> {
    let token = random_token();
    sqlx::query("INSERT INTO sessions (token_hash, user_id, expires_at) VALUES (?1, ?2, ?3)")
        .bind(sha256_hex(&token))
        .bind(user_id)
        .bind(now_ms() + ttl.as_millis() as i64)
        .execute(db)
        .await?;
    Ok(token)
}

pub async fn session_user(db: &Db, token: &str) -> Result<Option<User>> {
    sqlx::query_as(
        "SELECT u.id, u.email, u.password_hash FROM sessions s JOIN users u ON u.id = s.user_id
         WHERE s.token_hash = ?1 AND s.expires_at > ?2",
    )
    .bind(sha256_hex(token))
    .bind(now_ms())
    .fetch_optional(db)
    .await
}

pub async fn delete_session(db: &Db, token: &str) -> Result<()> {
    sqlx::query("DELETE FROM sessions WHERE token_hash = ?1 OR expires_at <= ?2")
        .bind(sha256_hex(token))
        .bind(now_ms())
        .execute(db)
        .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Organizations, teams, services

#[derive(Debug, Clone, FromRow)]
pub struct Organization {
    pub id: i64,
    pub name: String,
    pub slug: String,
    pub child_count: i64,
}

#[derive(Debug, Clone, FromRow)]
pub struct Team {
    pub id: i64,
    pub organization_id: i64,
    pub name: String,
    pub slug: String,
    pub child_count: i64,
}

#[derive(Debug, Clone, FromRow)]
pub struct Service {
    pub id: i64,
    pub team_id: i64,
    pub name: String,
    pub slug: String,
    pub description: String,
    pub child_count: i64,
}

pub async fn list_orgs(db: &Db) -> Result<Vec<Organization>> {
    sqlx::query_as(
        "SELECT o.id, o.name, o.slug, (SELECT COUNT(*) FROM teams t WHERE t.organization_id = o.id) AS child_count
         FROM organizations o ORDER BY o.name",
    )
    .fetch_all(db)
    .await
}

pub async fn get_org(db: &Db, id: i64) -> Result<Option<Organization>> {
    sqlx::query_as(
        "SELECT o.id, o.name, o.slug, (SELECT COUNT(*) FROM teams t WHERE t.organization_id = o.id) AS child_count
         FROM organizations o WHERE o.id = ?1",
    )
    .bind(id)
    .fetch_optional(db)
    .await
}

pub async fn create_org(db: &Db, name: &str, slug: &str) -> Result<i64> {
    let r = sqlx::query("INSERT INTO organizations (name, slug, created_at) VALUES (?1, ?2, ?3)")
        .bind(name)
        .bind(slug)
        .bind(now_ms())
        .execute(db)
        .await?;
    Ok(r.last_insert_rowid())
}

pub async fn delete_org(db: &Db, id: i64) -> Result<()> {
    sqlx::query("DELETE FROM organizations WHERE id = ?1")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn list_teams(db: &Db, org_id: i64) -> Result<Vec<Team>> {
    sqlx::query_as(
        "SELECT t.id, t.organization_id, t.name, t.slug, (SELECT COUNT(*) FROM services s WHERE s.team_id = t.id) AS child_count
         FROM teams t WHERE t.organization_id = ?1 ORDER BY t.name",
    )
    .bind(org_id)
    .fetch_all(db)
    .await
}

pub async fn get_team(db: &Db, id: i64) -> Result<Option<Team>> {
    sqlx::query_as(
        "SELECT t.id, t.organization_id, t.name, t.slug, (SELECT COUNT(*) FROM services s WHERE s.team_id = t.id) AS child_count
         FROM teams t WHERE t.id = ?1",
    )
    .bind(id)
    .fetch_optional(db)
    .await
}

pub async fn create_team(db: &Db, org_id: i64, name: &str, slug: &str) -> Result<i64> {
    let r = sqlx::query(
        "INSERT INTO teams (organization_id, name, slug, created_at) VALUES (?1, ?2, ?3, ?4)",
    )
    .bind(org_id)
    .bind(name)
    .bind(slug)
    .bind(now_ms())
    .execute(db)
    .await?;
    Ok(r.last_insert_rowid())
}

pub async fn delete_team(db: &Db, org_id: i64, id: i64) -> Result<()> {
    sqlx::query("DELETE FROM teams WHERE id = ?1 AND organization_id = ?2")
        .bind(id)
        .bind(org_id)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn list_services(db: &Db, team_id: i64) -> Result<Vec<Service>> {
    sqlx::query_as(
        "SELECT s.id, s.team_id, s.name, s.slug, s.description, (SELECT COUNT(*) FROM variations v WHERE v.service_id = s.id) AS child_count
         FROM services s WHERE s.team_id = ?1 ORDER BY s.name",
    )
    .bind(team_id)
    .fetch_all(db)
    .await
}

pub async fn get_service(db: &Db, id: i64) -> Result<Option<Service>> {
    sqlx::query_as(
        "SELECT s.id, s.team_id, s.name, s.slug, s.description, (SELECT COUNT(*) FROM variations v WHERE v.service_id = s.id) AS child_count
         FROM services s WHERE s.id = ?1",
    )
    .bind(id)
    .fetch_optional(db)
    .await
}

pub async fn create_service(
    db: &Db,
    team_id: i64,
    name: &str,
    slug: &str,
    description: &str,
) -> Result<i64> {
    let r = sqlx::query(
        "INSERT INTO services (team_id, name, slug, description, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
    )
    .bind(team_id)
    .bind(name)
    .bind(slug)
    .bind(description)
    .bind(now_ms())
    .execute(db)
    .await?;
    Ok(r.last_insert_rowid())
}

pub async fn delete_service(db: &Db, team_id: i64, id: i64) -> Result<()> {
    sqlx::query("DELETE FROM services WHERE id = ?1 AND team_id = ?2")
        .bind(id)
        .bind(team_id)
        .execute(db)
        .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// API keys

#[derive(Debug, Clone, FromRow)]
pub struct ApiKey {
    pub id: i64,
    pub name: String,
    pub prefix: String,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    pub revoked_at: Option<i64>,
}

pub const API_KEY_PREFIX: &str = "vk_";

pub async fn list_api_keys(db: &Db, service_id: i64) -> Result<Vec<ApiKey>> {
    sqlx::query_as(
        "SELECT id, name, prefix, created_at, last_used_at, revoked_at FROM api_keys
         WHERE service_id = ?1 ORDER BY revoked_at IS NOT NULL, created_at DESC",
    )
    .bind(service_id)
    .fetch_all(db)
    .await
}

/// Store a key for a service. With `plaintext = None` a random key is generated.
/// Returns the plaintext key; it is never stored and cannot be shown again.
pub async fn create_api_key(
    db: &Db,
    service_id: i64,
    name: &str,
    plaintext: Option<&str>,
) -> Result<String> {
    let key = plaintext
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{API_KEY_PREFIX}{}", random_token()));
    let prefix: String = key.chars().take(10).collect();
    sqlx::query(
        "INSERT INTO api_keys (service_id, name, prefix, key_hash, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
    )
    .bind(service_id)
    .bind(name)
    .bind(prefix)
    .bind(sha256_hex(&key))
    .bind(now_ms())
    .execute(db)
    .await?;
    Ok(key)
}

pub async fn revoke_api_key(db: &Db, service_id: i64, id: i64) -> Result<()> {
    sqlx::query("UPDATE api_keys SET revoked_at = ?1 WHERE id = ?2 AND service_id = ?3 AND revoked_at IS NULL")
        .bind(now_ms())
        .bind(id)
        .bind(service_id)
        .execute(db)
        .await?;
    Ok(())
}

/// Resolve an API key to its service id, recording (at most once a minute) that it was used.
pub async fn authenticate_api_key(db: &Db, key: &str) -> Result<Option<i64>> {
    service_for_key_hash(db, &sha256_hex(key)).await
}

/// Like [`authenticate_api_key`], for a key the caller has already hashed (the edge).
///
/// Records when the key was last used, to the minute. That write happens at
/// most once a minute per key and in the background: an UPDATE takes
/// SQLite's write lock even when it changes nothing, so running one on every
/// request would make every request wait for any write in progress.
pub async fn service_for_key_hash(db: &Db, hash: &str) -> Result<Option<i64>> {
    let row: Option<(i64, Option<i64>)> = sqlx::query_as(
        "SELECT service_id, last_used_at FROM api_keys WHERE key_hash = ?1 AND revoked_at IS NULL",
    )
    .bind(hash)
    .fetch_optional(db)
    .await?;
    let Some((service_id, last_used_at)) = row else {
        return Ok(None);
    };
    let now = now_ms();
    if last_used_at.is_none_or(|t| t < now - 60_000) {
        let (db, hash) = (db.clone(), hash.to_owned());
        tokio::spawn(async move {
            let result = sqlx::query(
                "UPDATE api_keys SET last_used_at = ?1 WHERE key_hash = ?2 AND (last_used_at IS NULL OR last_used_at < ?3)",
            )
            .bind(now)
            .bind(&hash)
            .bind(now - 60_000)
            .execute(&db)
            .await;
            if let Err(e) = result {
                tracing::warn!(error = %e, "recording when an API key was used");
            }
        });
    }
    Ok(Some(service_id))
}

// ---------------------------------------------------------------------------
// Context parameters

#[derive(Debug, Clone, FromRow)]
pub struct ContextParam {
    pub id: i64,
    pub key: String,
    pub kind: String,
    pub description: String,
    /// Kept on journey sessions, for breakdowns.
    pub journeys: bool,
}

pub async fn list_context_params(db: &Db, service_id: i64) -> Result<Vec<ContextParam>> {
    sqlx::query_as(
        "SELECT id, key, kind, description, journeys FROM context_params WHERE service_id = ?1 ORDER BY key",
    )
    .bind(service_id)
    .fetch_all(db)
    .await
}

pub async fn create_context_param(
    db: &Db,
    service_id: i64,
    key: &str,
    kind: &str,
    description: &str,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO context_params (service_id, key, kind, description) VALUES (?1, ?2, ?3, ?4)",
    )
    .bind(service_id)
    .bind(key)
    .bind(kind)
    .bind(description)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn delete_context_param(db: &Db, service_id: i64, id: i64) -> Result<()> {
    sqlx::query("DELETE FROM context_params WHERE id = ?1 AND service_id = ?2")
        .bind(id)
        .bind(service_id)
        .execute(db)
        .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Variations, variants, overrides

#[derive(Debug, Clone, FromRow)]
pub struct Variation {
    pub id: i64,
    pub service_id: i64,
    pub key: String,
    pub name: String,
    pub description: String,
    pub status: String,
    pub traffic_percent: i64,
    pub targeting: String,
    pub payload_schema: String,
    pub salt: String,
    pub winner_variant_id: Option<i64>,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub ended_at: Option<i64>,
    pub primary_goal: String,
    /// Name of the access token that created it (made by an agent or script).
    pub created_by: Option<String>,
}

impl Variation {
    pub fn status(&self) -> Status {
        Status::parse(&self.status).unwrap_or(Status::Draft)
    }

    pub fn conditions(&self) -> Vec<Condition> {
        serde_json::from_str(&self.targeting).unwrap_or_default()
    }

    pub fn schema(&self) -> Schema {
        serde_json::from_str(&self.payload_schema).unwrap_or_default()
    }
}

#[derive(Debug, Clone, FromRow)]
pub struct VariationSummary {
    pub id: i64,
    pub key: String,
    pub name: String,
    pub status: String,
    pub variant_count: i64,
    pub exposed_units: i64,
    pub converted_units: i64,
}

#[derive(Debug, Clone, FromRow)]
pub struct Variant {
    pub id: i64,
    pub variation_id: i64,
    pub key: String,
    pub name: String,
    pub weight: i64,
    pub is_control: bool,
    pub payload: String,
}

#[derive(Debug, Clone, FromRow)]
pub struct Override {
    pub id: i64,
    pub attribute: String,
    pub value: String,
    pub variant_id: i64,
    pub variant_key: String,
}

const VARIATION_COLUMNS: &str = "id, service_id, key, name, description, status, traffic_percent, targeting, payload_schema, salt, winner_variant_id, created_at, started_at, ended_at, primary_goal, created_by";

pub async fn list_variation_summaries(db: &Db, service_id: i64) -> Result<Vec<VariationSummary>> {
    sqlx::query_as(
        "SELECT v.id, v.key, v.name, v.status,
            (SELECT COUNT(*) FROM variants x WHERE x.variation_id = v.id) AS variant_count,
            (SELECT COUNT(DISTINCT unit_id) FROM events e WHERE e.variation_id = v.id AND e.kind = 'impression') AS exposed_units,
            (SELECT COUNT(DISTINCT unit_id) FROM events e WHERE e.variation_id = v.id AND e.kind = 'conversion') AS converted_units
         FROM variations v WHERE v.service_id = ?1
         ORDER BY CASE v.status WHEN 'running' THEN 0 WHEN 'draft' THEN 1 WHEN 'paused' THEN 2 ELSE 3 END, v.created_at DESC",
    )
    .bind(service_id)
    .fetch_all(db)
    .await
}

pub async fn get_variation(db: &Db, id: i64) -> Result<Option<Variation>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {VARIATION_COLUMNS} FROM variations WHERE id = ?1"
    )))
    .bind(id)
    .fetch_optional(db)
    .await
}

/// Create a variation with a default `control` and `treatment` variant.
pub async fn create_variation(
    db: &Db,
    service_id: i64,
    key: &str,
    name: &str,
    description: &str,
) -> Result<i64> {
    let mut tx = db.begin().await?;
    let id = sqlx::query(
        "INSERT INTO variations (service_id, key, name, description, salt, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )
    .bind(service_id)
    .bind(key)
    .bind(name)
    .bind(description)
    .bind(random_token()[..16].to_owned())
    .bind(now_ms())
    .execute(&mut *tx)
    .await?
    .last_insert_rowid();
    for (pos, (vkey, vname, control)) in [
        ("control", "Control", true),
        ("treatment", "Treatment", false),
    ]
    .into_iter()
    .enumerate()
    {
        sqlx::query(
            "INSERT INTO variants (variation_id, key, name, weight, is_control, position) VALUES (?1, ?2, ?3, 1, ?4, ?5)",
        )
        .bind(id)
        .bind(vkey)
        .bind(vname)
        .bind(control)
        .bind(pos as i64)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(id)
}

pub async fn update_variation_details(
    db: &Db,
    id: i64,
    name: &str,
    description: &str,
    primary_goal: &str,
) -> Result<()> {
    sqlx::query(
        "UPDATE variations SET name = ?1, description = ?2, primary_goal = ?3 WHERE id = ?4",
    )
    .bind(name)
    .bind(description)
    .bind(primary_goal)
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn set_variation_status(
    db: &Db,
    id: i64,
    status: Status,
    winner: Option<i64>,
) -> Result<()> {
    let now = now_ms();
    sqlx::query(
        "UPDATE variations SET status = ?1,
            started_at = CASE WHEN ?1 = 'running' THEN COALESCE(started_at, ?2) ELSE started_at END,
            ended_at = CASE WHEN ?1 = 'completed' THEN ?2 WHEN ?1 = 'running' THEN NULL ELSE ended_at END,
            winner_variant_id = CASE WHEN ?1 = 'completed' THEN ?3 ELSE NULL END
         WHERE id = ?4",
    )
    .bind(status.as_str())
    .bind(now)
    .bind(winner)
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn set_targeting(
    db: &Db,
    id: i64,
    traffic_percent: i64,
    conditions: &[Condition],
) -> Result<()> {
    sqlx::query("UPDATE variations SET traffic_percent = ?1, targeting = ?2 WHERE id = ?3")
        .bind(traffic_percent)
        .bind(serde_json::to_string(conditions).expect("conditions serialize"))
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn set_payload_schema(db: &Db, id: i64, schema: &[schema::Field]) -> Result<()> {
    sqlx::query("UPDATE variations SET payload_schema = ?1 WHERE id = ?2")
        .bind(serde_json::to_string(schema).expect("schema serializes"))
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// Drop a field from every variant payload of a variation (after it left the schema).
pub async fn remove_payload_key(db: &Db, variation_id: i64, key: &str) -> Result<()> {
    sqlx::query(
        "UPDATE variants SET payload = json_remove(payload, '$.\"' || ?1 || '\"')
         WHERE variation_id = ?2 AND json_type(payload) = 'object'",
    )
    .bind(key)
    .bind(variation_id)
    .execute(db)
    .await?;
    Ok(())
}

/// Wipe collected data and assignments, e.g. after a QA run.
pub async fn reset_variation_data(db: &Db, id: i64) -> Result<()> {
    let mut tx = db.begin().await?;
    sqlx::query("DELETE FROM events WHERE variation_id = ?1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM assignments WHERE variation_id = ?1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

pub async fn delete_variation(db: &Db, service_id: i64, id: i64) -> Result<()> {
    sqlx::query("DELETE FROM variations WHERE id = ?1 AND service_id = ?2")
        .bind(id)
        .bind(service_id)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn list_variants(db: &Db, variation_id: i64) -> Result<Vec<Variant>> {
    sqlx::query_as(
        "SELECT id, variation_id, key, name, weight, is_control, payload FROM variants
         WHERE variation_id = ?1 ORDER BY position, id",
    )
    .bind(variation_id)
    .fetch_all(db)
    .await
}

pub async fn create_variant(
    db: &Db,
    variation_id: i64,
    key: &str,
    name: &str,
    weight: i64,
    payload: &str,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO variants (variation_id, key, name, weight, payload, is_control, position)
         VALUES (?1, ?2, ?3, ?4, ?5,
            NOT EXISTS (SELECT 1 FROM variants WHERE variation_id = ?1),
            COALESCE((SELECT MAX(position) + 1 FROM variants WHERE variation_id = ?1), 0))",
    )
    .bind(variation_id)
    .bind(key)
    .bind(name)
    .bind(weight)
    .bind(payload)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn update_variant(
    db: &Db,
    variation_id: i64,
    id: i64,
    name: &str,
    weight: i64,
    payload: &str,
) -> Result<()> {
    sqlx::query("UPDATE variants SET name = ?1, weight = ?2, payload = ?3 WHERE id = ?4 AND variation_id = ?5")
        .bind(name)
        .bind(weight)
        .bind(payload)
        .bind(id)
        .bind(variation_id)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn set_control_variant(db: &Db, variation_id: i64, id: i64) -> Result<()> {
    sqlx::query("UPDATE variants SET is_control = (id = ?1) WHERE variation_id = ?2")
        .bind(id)
        .bind(variation_id)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn delete_variant(db: &Db, variation_id: i64, id: i64) -> Result<()> {
    let mut tx = db.begin().await?;
    sqlx::query("DELETE FROM variants WHERE id = ?1 AND variation_id = ?2")
        .bind(id)
        .bind(variation_id)
        .execute(&mut *tx)
        .await?;
    // Keep exactly one control if any variants remain.
    sqlx::query(
        "UPDATE variants SET is_control = 1 WHERE variation_id = ?1
           AND NOT EXISTS (SELECT 1 FROM variants WHERE variation_id = ?1 AND is_control)
           AND id = (SELECT id FROM variants WHERE variation_id = ?1 ORDER BY position, id LIMIT 1)",
    )
    .bind(variation_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

pub async fn list_overrides(db: &Db, variation_id: i64) -> Result<Vec<Override>> {
    sqlx::query_as(
        "SELECT o.id, o.attribute, o.value, o.variant_id, v.key AS variant_key FROM overrides o
         JOIN variants v ON v.id = o.variant_id WHERE o.variation_id = ?1 ORDER BY o.attribute, o.value",
    )
    .bind(variation_id)
    .fetch_all(db)
    .await
}

pub async fn create_override(
    db: &Db,
    variation_id: i64,
    attribute: &str,
    value: &str,
    variant_id: i64,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO overrides (variation_id, attribute, value, variant_id)
         SELECT ?1, ?2, ?3, id FROM variants WHERE id = ?4 AND variation_id = ?1",
    )
    .bind(variation_id)
    .bind(attribute)
    .bind(value)
    .bind(variant_id)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn delete_override(db: &Db, variation_id: i64, id: i64) -> Result<()> {
    sqlx::query("DELETE FROM overrides WHERE id = ?1 AND variation_id = ?2")
        .bind(id)
        .bind(variation_id)
        .execute(db)
        .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Resolution and tracking

/// Load the engine configuration of every variation in a service.
pub async fn load_service_config(db: &Db, service_id: i64) -> Result<Vec<VariationConfig>> {
    let variations: Vec<Variation> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {VARIATION_COLUMNS} FROM variations WHERE service_id = ?1"
    )))
    .bind(service_id)
    .fetch_all(db)
    .await?;
    let variants: Vec<Variant> = sqlx::query_as(
        "SELECT x.id, x.variation_id, x.key, x.name, x.weight, x.is_control, x.payload FROM variants x
         JOIN variations v ON v.id = x.variation_id WHERE v.service_id = ?1 ORDER BY x.position, x.id",
    )
    .bind(service_id)
    .fetch_all(db)
    .await?;
    #[derive(FromRow)]
    struct Row {
        variation_id: i64,
        attribute: String,
        value: String,
        variant_id: i64,
    }
    let overrides: Vec<Row> = sqlx::query_as(
        "SELECT o.variation_id, o.attribute, o.value, o.variant_id FROM overrides o
         JOIN variations v ON v.id = o.variation_id WHERE v.service_id = ?1",
    )
    .bind(service_id)
    .fetch_all(db)
    .await?;

    Ok(variations
        .into_iter()
        .map(|v| {
            let payload_schema = v.schema();
            VariationConfig {
                id: v.id,
                status: v.status(),
                targeting: v.conditions(),
                traffic_percent: v.traffic_percent.clamp(0, 100) as u8,
                variants: variants
                    .iter()
                    .filter(|x| x.variation_id == v.id)
                    .map(|x| VariantConfig {
                        id: x.id,
                        key: x.key.clone(),
                        weight: x.weight.clamp(0, u32::MAX as i64) as u32,
                        is_control: x.is_control,
                        payload: schema::resolve_payload(
                            &payload_schema,
                            &serde_json::from_str(&x.payload).unwrap_or(Value::Null),
                        ),
                    })
                    .collect(),
                overrides: overrides
                    .iter()
                    .filter(|o| o.variation_id == v.id)
                    .map(|o| OverrideConfig {
                        attribute: o.attribute.clone(),
                        value: o.value.clone(),
                        variant_id: o.variant_id,
                    })
                    .collect(),
                key: v.key,
                salt: v.salt,
                winner_variant_id: v.winner_variant_id,
                payload_schema,
            }
        })
        .collect())
}

#[derive(Debug, Clone, FromRow)]
pub struct Assignment {
    pub variation_id: i64,
    pub variation_key: String,
    pub variation_status: String,
    pub variant_id: i64,
}

/// Assignments of a unit within a service, for variations that collect data.
pub async fn unit_assignments(db: &Db, service_id: i64, unit_id: &str) -> Result<Vec<Assignment>> {
    sqlx::query_as(
        "SELECT a.variation_id, v.key AS variation_key, v.status AS variation_status, a.variant_id FROM assignments a
         JOIN variations v ON v.id = a.variation_id
         WHERE v.service_id = ?1 AND a.unit_id = ?2 AND v.status IN ('running', 'paused')",
    )
    .bind(service_id)
    .bind(unit_id)
    .fetch_all(db)
    .await
}

/// A row to write for the app API: see [`crate::writer`], which batches them.
#[derive(Debug, Clone)]
pub enum Write {
    Assign {
        variation_id: i64,
        variant_id: i64,
        unit_id: String,
    },
    Impression {
        variation_id: i64,
        variant_id: i64,
        unit_id: String,
        at: i64,
    },
    Conversion {
        variation_id: i64,
        variant_id: i64,
        unit_id: String,
        goal: String,
        value: Option<f64>,
        at: i64,
    },
    /// One request to `POST /api/v1/journeys`.
    Journey(Box<crate::journeys::JourneyWrite>),
    /// Journey rollups and retention, from the background task.
    JourneyMaintenance(Box<crate::rollups::Maintenance>),
}

/// Rows per multi-row INSERT: 7 columns × 500 stays far below SQLite's
/// limit of 32766 bound parameters.
const ROWS_PER_INSERT: usize = 500;

/// Apply writes in a transaction of their own.
pub async fn apply_writes(db: &Db, writes: &[Write]) -> Result<()> {
    if writes.is_empty() {
        return Ok(());
    }
    let mut tx = db.begin().await?;
    insert_writes(&mut tx, &writes.iter().collect::<Vec<_>>()).await?;
    tx.commit().await
}

/// Insert writes on a connection (or inside a transaction), with one
/// multi-row INSERT per table per 500 rows.
pub async fn insert_writes(conn: &mut sqlx::SqliteConnection, writes: &[&Write]) -> Result<()> {
    let assigned_at = now_ms();
    let assignments: Vec<(i64, i64, &str)> = writes
        .iter()
        .filter_map(|w| match *w {
            Write::Assign {
                variation_id,
                variant_id,
                unit_id,
            } => Some((*variation_id, *variant_id, unit_id.as_str())),
            _ => None,
        })
        .collect();
    // (variation, variant, unit, kind, goal, value, at)
    type EventRow<'a> = (
        i64,
        i64,
        &'a str,
        &'static str,
        Option<&'a str>,
        Option<f64>,
        i64,
    );
    let events: Vec<EventRow> = writes
        .iter()
        .filter_map(|w| match *w {
            Write::Assign { .. } | Write::Journey(_) | Write::JourneyMaintenance(_) => None,
            Write::Impression {
                variation_id,
                variant_id,
                unit_id,
                at,
            } => Some((
                *variation_id,
                *variant_id,
                unit_id.as_str(),
                "impression",
                None,
                None,
                *at,
            )),
            Write::Conversion {
                variation_id,
                variant_id,
                unit_id,
                goal,
                value,
                at,
            } => Some((
                *variation_id,
                *variant_id,
                unit_id.as_str(),
                "conversion",
                Some(goal.as_str()),
                *value,
                *at,
            )),
        })
        .collect();

    for chunk in assignments.chunks(ROWS_PER_INSERT) {
        let sql = format!(
            "INSERT OR IGNORE INTO assignments (variation_id, unit_id, variant_id, assigned_at) VALUES {}",
            vec!["(?, ?, ?, ?)"; chunk.len()].join(", ")
        );
        let mut q = sqlx::query(sqlx::AssertSqlSafe(sql));
        for &(variation_id, variant_id, unit_id) in chunk {
            q = q
                .bind(variation_id)
                .bind(unit_id)
                .bind(variant_id)
                .bind(assigned_at);
        }
        q.execute(&mut *conn).await?;
    }
    for chunk in events.chunks(ROWS_PER_INSERT) {
        let sql = format!(
            "INSERT INTO events (variation_id, variant_id, unit_id, kind, goal, value, created_at) VALUES {}",
            vec!["(?, ?, ?, ?, ?, ?, ?)"; chunk.len()].join(", ")
        );
        let mut q = sqlx::query(sqlx::AssertSqlSafe(sql));
        for &(variation_id, variant_id, unit_id, kind, goal, value, at) in chunk {
            q = q
                .bind(variation_id)
                .bind(variant_id)
                .bind(unit_id)
                .bind(kind)
                .bind(goal)
                .bind(value)
                .bind(at);
        }
        q.execute(&mut *conn).await?;
    }
    for w in writes {
        match w {
            Write::Journey(journey) => crate::journeys::insert(conn, journey).await?,
            Write::JourneyMaintenance(m) => crate::rollups::apply(conn, m).await?,
            _ => {}
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Statistics

#[derive(Debug, Clone, FromRow)]
struct VariantCountsRow {
    variant_id: i64,
    impressions: i64,
    exposed_units: i64,
    conversions: i64,
    converted_units: i64,
    value_sum: f64,
}

/// Per-variant counts. `goal = None` counts conversions of every goal.
pub async fn variant_counts(
    db: &Db,
    variation_id: i64,
    goal: Option<&str>,
) -> Result<Vec<(i64, Counts)>> {
    let rows: Vec<VariantCountsRow> = sqlx::query_as(
        "SELECT x.id AS variant_id,
            (SELECT COUNT(*) FROM events e WHERE e.variation_id = ?1 AND e.kind = 'impression' AND e.variant_id = x.id) AS impressions,
            (SELECT COUNT(DISTINCT e.unit_id) FROM events e WHERE e.variation_id = ?1 AND e.kind = 'impression' AND e.variant_id = x.id) AS exposed_units,
            (SELECT COUNT(*) FROM events e WHERE e.variation_id = ?1 AND e.kind = 'conversion' AND e.variant_id = x.id AND (?2 IS NULL OR e.goal = ?2)) AS conversions,
            (SELECT COUNT(DISTINCT e.unit_id) FROM events e WHERE e.variation_id = ?1 AND e.kind = 'conversion' AND e.variant_id = x.id AND (?2 IS NULL OR e.goal = ?2)) AS converted_units,
            (SELECT CAST(COALESCE(SUM(e.value), 0) AS REAL) FROM events e WHERE e.variation_id = ?1 AND e.kind = 'conversion' AND e.variant_id = x.id AND (?2 IS NULL OR e.goal = ?2)) AS value_sum
         FROM variants x WHERE x.variation_id = ?1 ORDER BY x.position, x.id",
    )
    .bind(variation_id)
    .bind(goal)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            (
                r.variant_id,
                Counts {
                    impressions: r.impressions,
                    exposed_units: r.exposed_units,
                    conversions: r.conversions,
                    converted_units: r.converted_units,
                    value_sum: r.value_sum,
                },
            )
        })
        .collect())
}

pub async fn goals(db: &Db, variation_id: i64) -> Result<Vec<String>> {
    sqlx::query_scalar(
        "SELECT DISTINCT goal FROM events WHERE variation_id = ?1 AND kind = 'conversion' AND goal IS NOT NULL ORDER BY goal",
    )
    .bind(variation_id)
    .fetch_all(db)
    .await
}

#[derive(Debug, Clone, FromRow)]
pub struct DailyRow {
    pub day: String,
    pub variant_id: i64,
    /// Units whose first impression happened this day.
    pub new_exposed: i64,
    /// Units whose first conversion (for the goal) happened this day.
    pub new_converted: i64,
}

/// Per-day counts of newly exposed and newly converted units, oldest first.
/// Summed cumulatively they reproduce the unit-based conversion rate.
pub async fn daily_counts(db: &Db, variation_id: i64, goal: Option<&str>) -> Result<Vec<DailyRow>> {
    sqlx::query_as(
        "SELECT day, variant_id, SUM(exposed) AS new_exposed, SUM(converted) AS new_converted FROM (
            SELECT date(MIN(created_at) / 1000, 'unixepoch') AS day, variant_id, 1 AS exposed, 0 AS converted
              FROM events WHERE variation_id = ?1 AND kind = 'impression' GROUP BY variant_id, unit_id
            UNION ALL
            SELECT date(MIN(created_at) / 1000, 'unixepoch') AS day, variant_id, 0 AS exposed, 1 AS converted
              FROM events WHERE variation_id = ?1 AND kind = 'conversion' AND (?2 IS NULL OR goal = ?2)
              GROUP BY variant_id, unit_id
         ) GROUP BY day, variant_id ORDER BY day",
    )
    .bind(variation_id)
    .bind(goal)
    .fetch_all(db)
    .await
}

/// Make a string usable as a slug/key: lowercase ascii, digits, `-` and `_`.
pub fn slugify(input: &str) -> String {
    let mut out = String::new();
    for c in input.trim().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if (c == '-' || c == '_' || c.is_whitespace())
            && !out.ends_with('-')
            && !out.is_empty()
        {
            out.push(if c == '_' { '_' } else { '-' });
        }
    }
    out.trim_end_matches(['-', '_']).to_owned()
}

pub fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        && key
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
}

/// Attribute names for context params follow JS identifier style (`userId`, `plan_tier`).
pub fn valid_attribute(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-')
}

pub use engine::value_to_string;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_and_keys() {
        assert_eq!(slugify("  Hero Headline Test! "), "hero-headline-test");
        assert_eq!(slugify("checkout_button"), "checkout_button");
        assert!(valid_key("hero-1"));
        assert!(!valid_key("-hero"));
        assert!(!valid_key("Hero"));
        assert!(valid_attribute("userId"));
        assert!(!valid_attribute("user id"));
    }
}

// ---------------------------------------------------------------------------
// Lookups by key (management API)

pub async fn find_variation_by_key(
    db: &Db,
    service_id: i64,
    key: &str,
) -> Result<Option<Variation>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {VARIATION_COLUMNS} FROM variations WHERE service_id = ?1 AND key = ?2"
    )))
    .bind(service_id)
    .bind(key)
    .fetch_optional(db)
    .await
}

pub async fn set_variation_created_by(db: &Db, id: i64, token_name: &str) -> Result<()> {
    sqlx::query("UPDATE variations SET created_by = ?1 WHERE id = ?2")
        .bind(token_name)
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// Whether a variant has any impressions or conversions.
pub async fn variant_has_data(db: &Db, variant_id: i64) -> Result<bool> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM events WHERE variant_id = ?1)")
        .bind(variant_id)
        .fetch_one(db)
        .await
}

pub async fn all_services(db: &Db) -> Result<Vec<ServicePath>> {
    sqlx::query_as(
        "SELECT s.id, s.name, s.description, s.team_id, t.slug AS team_slug, t.name AS team_name,
                o.id AS org_id, o.slug AS org_slug, o.name AS org_name, s.slug
         FROM services s JOIN teams t ON t.id = s.team_id JOIN organizations o ON o.id = t.organization_id
         ORDER BY o.slug, t.slug, s.slug",
    )
    .fetch_all(db)
    .await
}

/// A service with its place in the hierarchy, e.g. `acme/web/storefront`.
#[derive(Debug, Clone, FromRow)]
pub struct ServicePath {
    pub id: i64,
    pub name: String,
    pub slug: String,
    pub description: String,
    pub team_id: i64,
    pub team_slug: String,
    pub team_name: String,
    pub org_id: i64,
    pub org_slug: String,
    pub org_name: String,
}

impl ServicePath {
    pub fn path(&self) -> String {
        format!("{}/{}/{}", self.org_slug, self.team_slug, self.slug)
    }
}

// ---------------------------------------------------------------------------
// Access tokens (management API / MCP)

pub const ACCESS_TOKEN_PREFIX: &str = "vpat_";

#[derive(Debug, Clone, FromRow)]
pub struct AccessToken {
    pub id: i64,
    pub user_id: i64,
    pub name: String,
    pub prefix: String,
    pub scopes: String,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    pub revoked_at: Option<i64>,
}

impl AccessToken {
    pub fn has_scope(&self, scope: &str) -> bool {
        self.scopes.split(',').any(|s| s == scope)
    }
}

const TOKEN_COLUMNS: &str =
    "id, user_id, name, prefix, scopes, created_at, last_used_at, revoked_at";

pub async fn list_access_tokens(db: &Db, user_id: i64) -> Result<Vec<AccessToken>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {TOKEN_COLUMNS} FROM access_tokens WHERE user_id = ?1
         ORDER BY revoked_at IS NOT NULL, created_at DESC"
    )))
    .bind(user_id)
    .fetch_all(db)
    .await
}

/// Create a token and return its plaintext; it is never stored and cannot be shown again.
pub async fn create_access_token(
    db: &Db,
    user_id: i64,
    name: &str,
    scopes: &[&str],
) -> Result<String> {
    let token = format!("{ACCESS_TOKEN_PREFIX}{}", random_token());
    let prefix: String = token.chars().take(12).collect();
    sqlx::query(
        "INSERT INTO access_tokens (user_id, name, prefix, token_hash, scopes, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )
    .bind(user_id)
    .bind(name)
    .bind(prefix)
    .bind(sha256_hex(&token))
    .bind(scopes.join(","))
    .bind(now_ms())
    .execute(db)
    .await?;
    Ok(token)
}

pub async fn revoke_access_token(db: &Db, user_id: i64, id: i64) -> Result<()> {
    sqlx::query("UPDATE access_tokens SET revoked_at = ?1 WHERE id = ?2 AND user_id = ?3 AND revoked_at IS NULL")
        .bind(now_ms())
        .bind(id)
        .bind(user_id)
        .execute(db)
        .await?;
    Ok(())
}

/// Look up a live token, recording (at most once a minute) that it was used.
pub async fn authenticate_access_token(db: &Db, token: &str) -> Result<Option<AccessToken>> {
    let hash = sha256_hex(token);
    let found: Option<AccessToken> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {TOKEN_COLUMNS} FROM access_tokens WHERE token_hash = ?1 AND revoked_at IS NULL"
    )))
    .bind(&hash)
    .fetch_optional(db)
    .await?;
    if found.is_some() {
        let now = now_ms();
        sqlx::query("UPDATE access_tokens SET last_used_at = ?1 WHERE token_hash = ?2 AND (last_used_at IS NULL OR last_used_at < ?3)")
            .bind(now)
            .bind(&hash)
            .bind(now - 60_000)
            .execute(db)
            .await?;
    }
    Ok(found)
}

// ---------------------------------------------------------------------------
// Audit log

#[derive(Debug, Clone, FromRow)]
pub struct AuditEntry {
    pub id: i64,
    pub organization_id: Option<i64>,
    pub at: i64,
    pub token_name: String,
    pub user_email: Option<String>,
    pub action: String,
    pub summary: String,
    pub service_id: Option<i64>,
    pub variation_id: Option<i64>,
}

pub struct NewAudit<'a> {
    pub user_id: i64,
    /// The access token's name, or `DASHBOARD` for changes made in the dashboard.
    pub token_name: &'a str,
    pub action: &'a str,
    pub summary: &'a str,
    pub organization_id: Option<i64>,
    pub service_id: Option<i64>,
    pub variation_id: Option<i64>,
}

/// `token_name` of audit entries made in the dashboard rather than with a token.
pub const DASHBOARD: &str = "dashboard";

pub async fn audit(db: &Db, entry: NewAudit<'_>) -> Result<()> {
    sqlx::query(
        "INSERT INTO audit_log (at, user_id, token_name, action, summary, organization_id, service_id, variation_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )
    .bind(now_ms())
    .bind(entry.user_id)
    .bind(entry.token_name)
    .bind(entry.action)
    .bind(entry.summary)
    .bind(entry.organization_id)
    .bind(entry.service_id)
    .bind(entry.variation_id)
    .execute(db)
    .await?;
    Ok(())
}

/// Which audit entries a listing may show.
pub enum AuditScope<'a> {
    /// One service's entries.
    Service(i64),
    /// One variation's entries.
    Variation(i64),
    /// One organization's membership changes.
    Organization(i64),
    /// Entries of these services and organizations; `None` means every entry.
    Visible(Option<(&'a [i64], &'a [i64])>),
}

/// Newest first.
pub async fn list_audit(db: &Db, scope: AuditScope<'_>, limit: i64) -> Result<Vec<AuditEntry>> {
    let (mut service, mut variation, mut org, mut visible) = (None, None, None, None);
    match scope {
        AuditScope::Service(id) => service = Some(id),
        AuditScope::Variation(id) => variation = Some(id),
        AuditScope::Organization(id) => org = Some(id),
        AuditScope::Visible(None) => {}
        AuditScope::Visible(Some(ids)) => visible = Some(ids),
    }
    sqlx::query_as(
        "SELECT a.id, a.organization_id, a.at, a.token_name, u.email AS user_email, a.action, a.summary, a.service_id, a.variation_id
         FROM audit_log a LEFT JOIN users u ON u.id = a.user_id
         WHERE (?1 IS NULL OR a.service_id = ?1)
           AND (?2 IS NULL OR a.variation_id = ?2)
           AND (?3 IS NULL OR (a.organization_id = ?3 AND a.service_id IS NULL))
           AND (?4 IS NULL
                OR a.service_id IN (SELECT value FROM json_each(?4))
                OR (a.service_id IS NULL AND a.organization_id IN (SELECT value FROM json_each(?5))))
         ORDER BY a.at DESC, a.id DESC LIMIT ?6",
    )
    .bind(service)
    .bind(variation)
    .bind(org)
    .bind(visible.map(|(services, _)| json_ids(services)))
    .bind(json_ids(visible.map(|(_, orgs)| orgs).unwrap_or_default()))
    .bind(limit)
    .fetch_all(db)
    .await
}

fn json_ids(ids: &[i64]) -> String {
    serde_json::to_string(ids).expect("ids serialize")
}

pub async fn set_variant_position(
    db: &Db,
    variation_id: i64,
    key: &str,
    position: i64,
) -> Result<()> {
    sqlx::query("UPDATE variants SET position = ?1 WHERE variation_id = ?2 AND key = ?3")
        .bind(position)
        .bind(variation_id)
        .bind(key)
        .execute(db)
        .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Edge sync

/// One stored assignment, with the cursor to continue paging after it.
#[derive(Debug, Clone, FromRow)]
pub struct AssignmentRow {
    pub cursor: i64,
    pub variation_id: i64,
    pub unit_id: String,
    pub variant_id: i64,
}

/// A service's assignments in storage order, `limit` at a time after `cursor`.
pub async fn assignments_page(
    db: &Db,
    service_id: i64,
    cursor: i64,
    limit: i64,
) -> Result<Vec<AssignmentRow>> {
    sqlx::query_as(
        "SELECT a.rowid AS cursor, a.variation_id, a.unit_id, a.variant_id FROM assignments a
         JOIN variations v ON v.id = a.variation_id
         WHERE v.service_id = ?1 AND a.rowid > ?2 ORDER BY a.rowid LIMIT ?3",
    )
    .bind(service_id)
    .bind(cursor)
    .bind(limit)
    .fetch_all(db)
    .await
}

/// What an edge source recorded: an assignment, an impression or a conversion.
#[derive(Debug, Clone)]
pub struct EdgeRecord {
    pub seq: i64,
    pub kind: EdgeKind,
    pub variation_id: i64,
    pub variant_id: i64,
    pub unit_id: String,
    pub at: i64,
}

#[derive(Debug, Clone)]
pub enum EdgeKind {
    Assign,
    Impression,
    Conversion { goal: String, value: Option<f64> },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IngestOutcome {
    /// The highest sequence number now delivered from this source.
    pub acked_seq: i64,
    pub inserted: u64,
    /// Already delivered, or referring to a variant that no longer exists in the service.
    pub skipped: u64,
}

/// Store an edge source's records in one transaction. Records at or below the
/// source's last delivered sequence number are skipped, so a batch that is
/// sent again (after a lost response) is recorded once.
pub async fn ingest_edge(
    db: &Db,
    service_id: i64,
    source: &str,
    records: &[EdgeRecord],
) -> Result<IngestOutcome> {
    // Only rows whose variant belongs to the variation, in this service.
    const BELONGS: &str =
        "EXISTS (SELECT 1 FROM variants x JOIN variations v ON v.id = x.variation_id
         WHERE x.id = ?3 AND x.variation_id = ?1 AND v.service_id = ?5)";
    let mut tx = db.begin().await?;
    let last: i64 = sqlx::query_scalar(
        "SELECT last_seq FROM edge_sources WHERE service_id = ?1 AND source = ?2",
    )
    .bind(service_id)
    .bind(source)
    .fetch_optional(&mut *tx)
    .await?
    .unwrap_or(0);
    let mut out = IngestOutcome {
        acked_seq: last,
        ..Default::default()
    };
    for r in records {
        out.acked_seq = out.acked_seq.max(r.seq);
        if r.seq <= last {
            out.skipped += 1;
            continue;
        }
        let (goal, value, sql) = match &r.kind {
            EdgeKind::Assign => (
                None,
                None,
                format!(
                    "INSERT OR IGNORE INTO assignments (variation_id, unit_id, variant_id, assigned_at)
                     SELECT ?1, ?2, ?3, ?4 WHERE {BELONGS}"
                ),
            ),
            EdgeKind::Impression => (
                None,
                None,
                format!(
                    "INSERT INTO events (variation_id, variant_id, unit_id, kind, created_at)
                     SELECT ?1, ?3, ?2, 'impression', ?4 WHERE {BELONGS}"
                ),
            ),
            EdgeKind::Conversion { goal, value } => (
                Some(goal.as_str()),
                *value,
                format!(
                    "INSERT INTO events (variation_id, variant_id, unit_id, kind, goal, value, created_at)
                     SELECT ?1, ?3, ?2, 'conversion', ?6, ?7, ?4 WHERE {BELONGS}"
                ),
            ),
        };
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(r.variation_id)
            .bind(&r.unit_id)
            .bind(r.variant_id)
            .bind(r.at)
            .bind(service_id);
        if let EdgeKind::Conversion { .. } = r.kind {
            query = query.bind(goal).bind(value);
        }
        let done = query.execute(&mut *tx).await?;
        if done.rows_affected() > 0 {
            out.inserted += 1;
        } else {
            out.skipped += 1;
        }
    }
    sqlx::query(
        "INSERT INTO edge_sources (service_id, source, last_seq, last_ingest_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (service_id, source) DO UPDATE SET last_seq = excluded.last_seq, last_ingest_at = excluded.last_ingest_at",
    )
    .bind(service_id)
    .bind(source)
    .bind(out.acked_seq)
    .bind(now_ms())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(out)
}

/// The last sequence number stored from an edge source.
pub async fn edge_last_seq(db: &Db, service_id: i64, source: &str) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT last_seq FROM edge_sources WHERE service_id = ?1 AND source = ?2",
    )
    .bind(service_id)
    .bind(source)
    .fetch_optional(db)
    .await?
    .unwrap_or(0))
}

pub async fn set_edge_last_seq(db: &Db, service_id: i64, source: &str, seq: i64) -> Result<()> {
    sqlx::query(
        "INSERT INTO edge_sources (service_id, source, last_seq, last_ingest_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (service_id, source) DO UPDATE SET
           last_seq = MAX(last_seq, excluded.last_seq), last_ingest_at = excluded.last_ingest_at",
    )
    .bind(service_id)
    .bind(source)
    .bind(seq)
    .bind(now_ms())
    .execute(db)
    .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Members, roles and invites

/// A user's instance-admin flag and memberships, as stored.
pub struct Memberships {
    pub is_admin: bool,
    /// (organization id, role)
    pub orgs: Vec<(i64, String)>,
    /// (team id, organization id, role)
    pub teams: Vec<(i64, i64, String)>,
}

pub async fn memberships(db: &Db, user_id: i64) -> Result<Memberships> {
    let is_admin: bool = sqlx::query_scalar("SELECT is_admin FROM users WHERE id = ?1")
        .bind(user_id)
        .fetch_optional(db)
        .await?
        .unwrap_or(false);
    let orgs =
        sqlx::query_as("SELECT organization_id, role FROM organization_members WHERE user_id = ?1")
            .bind(user_id)
            .fetch_all(db)
            .await?;
    let teams = sqlx::query_as(
        "SELECT m.team_id, t.organization_id, m.role
         FROM team_members m JOIN teams t ON t.id = m.team_id WHERE m.user_id = ?1",
    )
    .bind(user_id)
    .fetch_all(db)
    .await?;
    Ok(Memberships {
        is_admin,
        orgs,
        teams,
    })
}

pub async fn set_user_admin(db: &Db, email: &str, admin: bool) -> Result<bool> {
    let done = sqlx::query("UPDATE users SET is_admin = ?2 WHERE email = ?1")
        .bind(email)
        .bind(admin)
        .execute(db)
        .await?;
    Ok(done.rows_affected() > 0)
}

#[derive(Debug, Clone, FromRow)]
pub struct Member {
    pub user_id: i64,
    pub email: String,
    pub role: String,
}

pub async fn org_members(db: &Db, org_id: i64) -> Result<Vec<Member>> {
    sqlx::query_as(
        "SELECT m.user_id, u.email, m.role FROM organization_members m JOIN users u ON u.id = m.user_id
         WHERE m.organization_id = ?1
         ORDER BY CASE m.role WHEN 'owner' THEN 0 WHEN 'admin' THEN 1 ELSE 2 END, u.email",
    )
    .bind(org_id)
    .fetch_all(db)
    .await
}

pub async fn team_members(db: &Db, team_id: i64) -> Result<Vec<Member>> {
    sqlx::query_as(
        "SELECT m.user_id, u.email, m.role FROM team_members m JOIN users u ON u.id = m.user_id
         WHERE m.team_id = ?1
         ORDER BY CASE m.role WHEN 'maintainer' THEN 0 WHEN 'editor' THEN 1 ELSE 2 END, u.email",
    )
    .bind(team_id)
    .fetch_all(db)
    .await
}

pub async fn org_role(db: &Db, org_id: i64, user_id: i64) -> Result<Option<String>> {
    sqlx::query_scalar(
        "SELECT role FROM organization_members WHERE organization_id = ?1 AND user_id = ?2",
    )
    .bind(org_id)
    .bind(user_id)
    .fetch_optional(db)
    .await
}

pub async fn count_org_owners(db: &Db, org_id: i64) -> Result<i64> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM organization_members WHERE organization_id = ?1 AND role = 'owner'",
    )
    .bind(org_id)
    .fetch_one(db)
    .await
}

/// Add a user to an organization or change their role there.
pub async fn set_org_member(db: &Db, org_id: i64, user_id: i64, role: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO organization_members (organization_id, user_id, role, created_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (organization_id, user_id) DO UPDATE SET role = excluded.role",
    )
    .bind(org_id)
    .bind(user_id)
    .bind(role)
    .bind(now_ms())
    .execute(db)
    .await?;
    Ok(())
}

/// Make a user a plain member of an organization unless they already belong to it.
async fn ensure_org_member<'c>(
    conn: impl sqlx::SqliteExecutor<'c>,
    org_id: i64,
    user_id: i64,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO organization_members (organization_id, user_id, role, created_at) VALUES (?1, ?2, 'member', ?3)
         ON CONFLICT (organization_id, user_id) DO NOTHING",
    )
    .bind(org_id)
    .bind(user_id)
    .bind(now_ms())
    .execute(conn)
    .await?;
    Ok(())
}

/// Remove a user from an organization and from all its teams.
pub async fn remove_org_member(db: &Db, org_id: i64, user_id: i64) -> Result<()> {
    let mut tx = db.begin().await?;
    sqlx::query(
        "DELETE FROM team_members WHERE user_id = ?2
         AND team_id IN (SELECT id FROM teams WHERE organization_id = ?1)",
    )
    .bind(org_id)
    .bind(user_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM organization_members WHERE organization_id = ?1 AND user_id = ?2")
        .bind(org_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

/// Add a user to a team (and to its organization, as a member) or change their team role.
pub async fn set_team_member(
    db: &Db,
    org_id: i64,
    team_id: i64,
    user_id: i64,
    role: &str,
) -> Result<()> {
    let mut tx = db.begin().await?;
    ensure_org_member(&mut *tx, org_id, user_id).await?;
    sqlx::query(
        "INSERT INTO team_members (team_id, user_id, role, created_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (team_id, user_id) DO UPDATE SET role = excluded.role",
    )
    .bind(team_id)
    .bind(user_id)
    .bind(role)
    .bind(now_ms())
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

pub async fn remove_team_member(db: &Db, team_id: i64, user_id: i64) -> Result<()> {
    sqlx::query("DELETE FROM team_members WHERE team_id = ?1 AND user_id = ?2")
        .bind(team_id)
        .bind(user_id)
        .execute(db)
        .await?;
    Ok(())
}

/// Where a team, service or variation sits: (organization id, team id).
pub async fn team_place(db: &Db, team_id: i64) -> Result<Option<(i64, i64)>> {
    sqlx::query_as("SELECT organization_id, id FROM teams WHERE id = ?1")
        .bind(team_id)
        .fetch_optional(db)
        .await
}

pub async fn service_place(db: &Db, service_id: i64) -> Result<Option<(i64, i64)>> {
    sqlx::query_as(
        "SELECT t.organization_id, t.id FROM services s JOIN teams t ON t.id = s.team_id WHERE s.id = ?1",
    )
    .bind(service_id)
    .fetch_optional(db)
    .await
}

/// (organization id, team id, status)
pub async fn variation_place(db: &Db, variation_id: i64) -> Result<Option<(i64, i64, String)>> {
    sqlx::query_as(
        "SELECT t.organization_id, t.id, v.status FROM variations v
         JOIN services s ON s.id = v.service_id JOIN teams t ON t.id = s.team_id WHERE v.id = ?1",
    )
    .bind(variation_id)
    .fetch_optional(db)
    .await
}

pub const INVITE_TTL: Duration = Duration::from_secs(7 * 24 * 3600);

#[derive(Debug, Clone, FromRow)]
pub struct Invite {
    pub id: i64,
    pub organization_id: i64,
    pub org_name: String,
    pub team_id: Option<i64>,
    pub team_name: Option<String>,
    pub email: String,
    pub role: String,
    pub expires_at: i64,
}

const INVITE_COLUMNS: &str = "i.id, i.organization_id, o.name AS org_name, i.team_id, t.name AS team_name, i.email, i.role, i.expires_at
     FROM invites i JOIN organizations o ON o.id = i.organization_id LEFT JOIN teams t ON t.id = i.team_id";

/// Pending: neither accepted, revoked nor expired; `?{now}` binds the current time.
fn pending(now: u8) -> String {
    format!("i.accepted_at IS NULL AND i.revoked_at IS NULL AND i.expires_at > ?{now}")
}

/// Returns the invite's id and the token for its link.
pub async fn create_invite(
    db: &Db,
    org_id: i64,
    team_id: Option<i64>,
    email: &str,
    role: &str,
    created_by: i64,
) -> Result<(i64, String)> {
    let token = random_token();
    let now = now_ms();
    let id = sqlx::query_scalar(
        "INSERT INTO invites (organization_id, team_id, email, role, token_hash, created_by, created_at, expires_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) RETURNING id",
    )
    .bind(org_id)
    .bind(team_id)
    .bind(email)
    .bind(role)
    .bind(sha256_hex(&token))
    .bind(created_by)
    .bind(now)
    .bind(now + INVITE_TTL.as_millis() as i64)
    .fetch_one(db)
    .await?;
    Ok((id, token))
}

/// Pending invites of an organization, including those for its teams.
pub async fn list_invites(db: &Db, org_id: i64, team_id: Option<i64>) -> Result<Vec<Invite>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {INVITE_COLUMNS}
         WHERE i.organization_id = ?1 AND (?2 IS NULL OR i.team_id = ?2) AND {}
         ORDER BY i.created_at DESC",
        pending(3)
    )))
    .bind(org_id)
    .bind(team_id)
    .bind(now_ms())
    .fetch_all(db)
    .await
}

pub async fn revoke_invite(db: &Db, org_id: i64, id: i64) -> Result<Option<Invite>> {
    let invite = sqlx::query_as::<_, Invite>(sqlx::AssertSqlSafe(format!(
        "SELECT {INVITE_COLUMNS} WHERE i.id = ?1 AND i.organization_id = ?2 AND {}",
        pending(3)
    )))
    .bind(id)
    .bind(org_id)
    .bind(now_ms())
    .fetch_optional(db)
    .await?;
    if invite.is_some() {
        sqlx::query("UPDATE invites SET revoked_at = ?2 WHERE id = ?1")
            .bind(id)
            .bind(now_ms())
            .execute(db)
            .await?;
    }
    Ok(invite)
}

/// A pending invite by the token from its link.
pub async fn invite_by_token(db: &Db, token: &str) -> Result<Option<Invite>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {INVITE_COLUMNS} WHERE i.token_hash = ?1 AND {}",
        pending(2)
    )))
    .bind(sha256_hex(token))
    .bind(now_ms())
    .fetch_optional(db)
    .await
}

/// Apply every pending invite for the user's email, and return them.
/// A role is only ever raised by an invite, never lowered.
pub async fn accept_invites(db: &Db, user: &User) -> Result<Vec<Invite>> {
    let pending: Vec<Invite> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {INVITE_COLUMNS} WHERE i.email = ?1 AND {} ORDER BY i.id",
        pending(2)
    )))
    .bind(&user.email)
    .bind(now_ms())
    .fetch_all(db)
    .await?;
    if pending.is_empty() {
        return Ok(pending);
    }
    let rank = |role: &str| match role {
        "owner" | "maintainer" => 3,
        "admin" | "editor" => 2,
        _ => 1,
    };
    let mut tx = db.begin().await?;
    for invite in &pending {
        match invite.team_id {
            None => {
                let current: Option<String> = sqlx::query_scalar(
                    "SELECT role FROM organization_members WHERE organization_id = ?1 AND user_id = ?2",
                )
                .bind(invite.organization_id)
                .bind(user.id)
                .fetch_optional(&mut *tx)
                .await?;
                if current
                    .as_deref()
                    .is_none_or(|c| rank(c) < rank(&invite.role))
                {
                    sqlx::query(
                        "INSERT INTO organization_members (organization_id, user_id, role, created_at) VALUES (?1, ?2, ?3, ?4)
                         ON CONFLICT (organization_id, user_id) DO UPDATE SET role = excluded.role",
                    )
                    .bind(invite.organization_id)
                    .bind(user.id)
                    .bind(&invite.role)
                    .bind(now_ms())
                    .execute(&mut *tx)
                    .await?;
                }
            }
            Some(team_id) => {
                ensure_org_member(&mut *tx, invite.organization_id, user.id).await?;
                let current: Option<String> = sqlx::query_scalar(
                    "SELECT role FROM team_members WHERE team_id = ?1 AND user_id = ?2",
                )
                .bind(team_id)
                .bind(user.id)
                .fetch_optional(&mut *tx)
                .await?;
                if current
                    .as_deref()
                    .is_none_or(|c| rank(c) < rank(&invite.role))
                {
                    sqlx::query(
                        "INSERT INTO team_members (team_id, user_id, role, created_at) VALUES (?1, ?2, ?3, ?4)
                         ON CONFLICT (team_id, user_id) DO UPDATE SET role = excluded.role",
                    )
                    .bind(team_id)
                    .bind(user.id)
                    .bind(&invite.role)
                    .bind(now_ms())
                    .execute(&mut *tx)
                    .await?;
                }
            }
        }
        sqlx::query("UPDATE invites SET accepted_at = ?2 WHERE id = ?1")
            .bind(invite.id)
            .bind(now_ms())
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(pending)
}
