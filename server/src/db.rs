//! SQLite storage (plan §3.1/§4): WAL mode, `synchronous=NORMAL`, one writer
//! thread owning the write connection + a separate reader connection so queries
//! never block ingests. Prepared statements on hot paths; writes are batched:
//! ingest ops flush in ONE transaction every ~5 s or at 100 buffered rows
//! (whichever comes first). Auth/CRUD ops are "immediate": they flush any
//! pending batch first, then run in their own transaction and reply right away.
//!
//! Heartbeat merge (pinned v1 semantics, §13): on ingest, an event with the
//! SAME (user, device, bucket, `starttime_ms`) AND the exact same `data` JSON
//! string extends that row (`endtime = max(existing, incoming)`) and counts as
//! merged; otherwise it inserts. (§20.1 S4: the lookup is by EXACT starttime
//! equality, NOT "stream last row" — out-of-order batches and same-ts
//! different-data streams still find their own row instead of duplicating it.)
//! Idempotent: agents may retry freely.
//! Late-detail exception (audit finding 5 + §20.1 S11): same starttime with
//! `data` = stored data PLUS enrichment-only keys (`detail`/`detail_kind`/
//! `browser`, see [`DETAIL_LIKE_KEYS`]) → MERGE into that row (end = max,
//! richer data adopted) instead of inserting an overlapping duplicate.
//!
//! Readers (§20.1 S7): a small POOL of read connections (WAL allows concurrent
//! readers) checked out round-robin; the single writer connection stays on its
//! own thread so queries never block ingests.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rusqlite::{params, Connection, OptionalExtension, types};
use serde_json::{json, Value};
use tokio::sync::oneshot;

use crate::categories::{MatchField, MatchType};
use crate::error::AppError;
use crate::{bucket_defaults, timeutil, DEFAULT_IDLE_THRESHOLD_SECS, DEFAULT_RETENTION_DAYS};

/// Flush cadence for the batched write buffer.
const FLUSH_INTERVAL: Duration = Duration::from_secs(5);
/// Flush as soon as this many rows are buffered.
const FLUSH_ROW_LIMIT: usize = 100;

// ---------------------------------------------------------------------------
// Input types
// ---------------------------------------------------------------------------

/// A raw event as accepted from agents (data already enriched + serialized).
#[derive(Debug, Clone)]
pub struct RawEvent {
    pub bucket: String,
    pub timestamp_ms: i64,
    pub duration_ms: i64,
    /// Serialized JSON object — stored verbatim; merge compares this string.
    pub data: String,
}

/// Device identity from an ingest batch (§5.4). The tz fields carry the
/// DEVICE's local clock (UTC offset in minutes + timezone name) so analytics
/// day-bounds follow the machine that recorded the events — timestamps stay
/// absolute epoch ms; the offset is what makes day-bounds correct.
#[derive(Debug, Clone)]
pub struct DeviceSpec {
    pub id: String,
    pub hostname: Option<String>,
    pub os: Option<String>,
    /// Local UTC offset in minutes (positive = east of UTC), e.g. IST = 330.
    pub tz_offset_min: Option<i32>,
    pub tz_name: Option<String>,
}

/// One category rule as submitted via PUT /categories.
#[derive(Debug, Clone)]
pub struct CategoryInsert {
    pub name: String,
    pub color: String,
    pub priority: i64,
    pub match_field: MatchField,
    pub match_type: MatchType,
    pub pattern: String,
    pub productivity: Option<String>,
}

/// One goal as submitted via POST /goals.
#[derive(Debug, Clone)]
pub struct GoalInsert {
    pub name: String,
    pub direction: String,
    pub target_ms: i64,
    pub target_kind: String,
    pub target_ref: Option<String>,
    pub schedule: Option<String>,
}

/// Partial goal update (None = leave unchanged).
#[derive(Debug, Clone, Default)]
pub struct GoalUpdate {
    pub name: Option<String>,
    pub direction: Option<String>,
    pub target_ms: Option<i64>,
    pub target_kind: Option<String>,
    pub target_ref: Option<String>,
    pub schedule: Option<String>,
}

// ---------------------------------------------------------------------------
// Read-row types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct UserRow {
    pub id: i64,
    pub username: String,
    pub password_hash: String,
    pub role: String,
}

/// Admin user-list metadata only — never personal data (§5.2 privacy rule).
#[derive(Debug, Clone, serde::Serialize)]
pub struct UserMeta {
    pub id: i64,
    pub username: String,
    pub role: String,
    pub created_ms: i64,
    pub device_count: i64,
    pub last_seen_ms: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct EventRow {
    pub id: i64,
    pub bucket_id: String,
    pub device_id: String,
    /// Clipped to the requested range.
    pub starttime_ms: i64,
    pub endtime_ms: i64,
    pub data: Value,
}

#[derive(Debug, Clone)]
pub struct DeviceRow {
    pub id: String,
    pub hostname: Option<String>,
    pub os: Option<String>,
    pub last_seen_ms: i64,
    /// Per-device tracking toggle: disabled devices are ignored at ingest and
    /// excluded from analytics/summaries (rows stay in the DB).
    pub enabled: bool,
    /// Device's local UTC offset in minutes (shipped by the agent on ingest);
    /// None when the device never reported its clock.
    pub tz_offset_min: Option<i64>,
    pub tz_name: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CategoryRow {
    pub id: i64,
    pub name: String,
    pub color: String,
    pub priority: i64,
    pub match_field: String,
    pub match_type: String,
    pub pattern: String,
    pub productivity: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TagRow {
    pub id: i64,
    pub name: String,
    pub color: Option<String>,
}

#[derive(Debug, Clone)]
pub struct GoalRow {
    pub id: i64,
    pub name: String,
    pub direction: String,
    pub target_ms: i64,
    pub target_kind: String,
    pub target_ref: Option<String>,
    pub schedule: Option<String>,
    pub created_ms: i64,
}

#[derive(Debug, Clone)]
pub struct UserSettings {
    pub retention_days: i64,
    pub idle_threshold_secs: i64,
    pub day_start_hour: u32,
    pub paused: bool,
    /// 0 = paused indefinitely; >0 = pause expires at this epoch ms.
    pub pause_until_ms: i64,
    /// User-chosen UTC offset in minutes for the MERGED multi-device default
    /// view (nullable — NULL falls back to single-device tz / server-local).
    pub tz_offset_min: Option<i64>,
}

impl UserSettings {
    /// Effective pause state at `now_ms` (expiry-aware).
    pub fn is_paused_at(&self, now_ms: i64) -> bool {
        self.paused && (self.pause_until_ms <= 0 || self.pause_until_ms > now_ms)
    }
}

// ---------------------------------------------------------------------------
// Write ops
// ---------------------------------------------------------------------------

type ImmediateReply = oneshot::Sender<Result<Value, String>>;

struct IngestJob {
    user_id: i64,
    device: DeviceSpec,
    events: Vec<RawEvent>,
    /// (inserted, merged, device_disabled) — the bool is true when the batch
    /// was ignored entirely because the device is toggled off.
    reply: oneshot::Sender<Result<(usize, usize, bool), String>>,
}

struct TouchJob {
    key_id: i64,
    now_ms: i64,
}

/// Ops that run immediately (own transaction, immediate reply). Never batched.
enum ImmediateJob {
    CreateSession { token_hash: String, user_id: i64, created_ms: i64, expires_ms: i64 },
    DeleteSession { token_hash: String },
    CreateUser { username: String, password_hash: String, role: String, created_ms: i64 },
    SetUserPassword { user_id: i64, password_hash: String },
    DeleteUser { user_id: i64 },
    CreateApiKey { user_id: i64, name: String, key_hash: String, prefix: String, created_ms: i64 },
    DeleteApiKey { user_id: i64, key_id: i64 },
    ReplaceCategories { user_id: i64, cats: Vec<CategoryInsert> },
    CreateTag { user_id: i64, name: String, color: Option<String> },
    DeleteTag { user_id: i64, tag_id: i64 },
    AttachEventTag { event_id: i64, tag_id: i64 },
    CreateGoal { user_id: i64, goal: GoalInsert, created_ms: i64 },
    UpdateGoal { user_id: i64, goal_id: i64, update: GoalUpdate },
    DeleteGoal { user_id: i64, goal_id: i64 },
    UpsertSettings { user_id: i64, pairs: Vec<(String, String)>, retention_days: Option<i64> },
    PurgeUser { user_id: i64, before_ms: i64 },
    PurgeExpiredSessions,
    SetDeviceEnabled { user_id: i64, device_id: String, enabled: bool },
    SeedDefaultCategories { user_id: i64 },
}

enum WriteOp {
    Ingest(IngestJob),
    Touch(TouchJob),
    Immediate(ImmediateJob, ImmediateReply),
}

/// Prepared statements owned by the writer thread (prepared once, reused).
struct WriteStmts<'c> {
    device_upsert: rusqlite::Statement<'c>,
    device_enabled: rusqlite::Statement<'c>,
    device_enabled_update: rusqlite::Statement<'c>,
    bucket_insert: rusqlite::Statement<'c>,
    event_at_ts: rusqlite::Statement<'c>,
    event_insert: rusqlite::Statement<'c>,
    event_extend: rusqlite::Statement<'c>,
    event_enrich: rusqlite::Statement<'c>,
    apikey_touch: rusqlite::Statement<'c>,
    session_insert: rusqlite::Statement<'c>,
    session_delete: rusqlite::Statement<'c>,
    session_delete_user: rusqlite::Statement<'c>,
    session_purge_expired: rusqlite::Statement<'c>,
    user_insert: rusqlite::Statement<'c>,
    user_password_update: rusqlite::Statement<'c>,
    apikey_insert: rusqlite::Statement<'c>,
    apikey_delete: rusqlite::Statement<'c>,
    categories_delete_user: rusqlite::Statement<'c>,
    category_insert: rusqlite::Statement<'c>,
    tag_insert: rusqlite::Statement<'c>,
    tag_delete: rusqlite::Statement<'c>,
    event_tag_insert: rusqlite::Statement<'c>,
    goal_insert: rusqlite::Statement<'c>,
    goal_delete: rusqlite::Statement<'c>,
    setting_upsert: rusqlite::Statement<'c>,
    retention_update: rusqlite::Statement<'c>,
    purge_events: rusqlite::Statement<'c>,
}

/// Concurrent reader connections — WAL lets readers run in parallel, so a pool
/// (not one mutexed connection) keeps analytics reads from serializing behind
/// each other (§20.1 S7). Reader page cache is halved vs the writer so the
/// pool stays RAM-safe.
const READER_POOL_SIZE: usize = 4;
const READER_CACHE_KB: i32 = -4000;
const WRITER_CACHE_KB: i32 = -8000;

/// A pool of read connections. [`acquire`] blocks until one is free, then
/// checks it out; [`ReaderGuard`] returns it on drop (even on panic unwind),
/// so a failed query can never leak a pool slot.
struct ReaderPool {
    conns: Mutex<Vec<Connection>>,
    cond: Condvar,
}

impl ReaderPool {
    fn new(conns: Vec<Connection>) -> Self {
        Self { conns: Mutex::new(conns), cond: Condvar::new() }
    }

    fn acquire(&self) -> ReaderGuard<'_> {
        let mut conns = self.conns.lock().unwrap_or_else(|e| e.into_inner());
        while conns.is_empty() {
            conns = self.cond.wait(conns).unwrap_or_else(|e| e.into_inner());
        }
        ReaderGuard { conn: conns.pop(), pool: self }
    }
}

/// RAII checkout of one pooled reader connection.
struct ReaderGuard<'a> {
    conn: Option<Connection>,
    pool: &'a ReaderPool,
}

impl ReaderGuard<'_> {
    fn conn(&self) -> &Connection {
        self.conn.as_ref().expect("checked-out reader guard")
    }
}

impl Drop for ReaderGuard<'_> {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            let mut conns = self.pool.conns.lock().unwrap_or_else(|e| e.into_inner());
            conns.push(conn);
            self.pool.cond.notify_one();
        }
    }
}

/// Handle shared across the app: reader pool + writer channel.
#[derive(Clone)]
pub struct Db {
    pool: Arc<ReaderPool>,
    writer_tx: Sender<WriteOp>,
}

impl Db {
    /// Open (or create) the DB at `path`, run pragmas + schema, and spawn the
    /// writer thread. The writer exits once every [`Db`] clone is dropped.
    pub fn open(path: &Path) -> Result<Db, AppError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| {
                    AppError::internal(format!("cannot create data directory {}: {e}", parent.display()))
                })?;
            }
        }

        // Reader pool (queries only). On failure, translate the raw SQLite
        // error into an actionable message (path + dir exists + dir writable)
        // — the classic deployment failure is a root-owned host bind mount vs
        // the container's non-root runtime UID, which SQLite otherwise reports
        // only as "unable to open database file".
        let mut pool_conns = Vec::with_capacity(READER_POOL_SIZE);
        for i in 0..READER_POOL_SIZE {
            let conn = match Connection::open(path) {
                Ok(conn) => conn,
                Err(e) => return Err(open_error(path, e)),
            };
            apply_pragmas(&conn, READER_CACHE_KB).map_err(AppError::from_sqlite)?;
            if i == 0 {
                init_schema(&conn).map_err(AppError::from_sqlite)?;
            }
            conn.busy_timeout(Duration::from_secs(5)).map_err(AppError::from_sqlite)?;
            pool_conns.push(conn);
        }

        // Writer connection on its own thread.
        let writer_path = path.to_path_buf();
        let (tx, rx) = mpsc::channel::<WriteOp>();
        std::thread::Builder::new()
            .name("db-writer".into())
            .spawn(move || match open_writer(&writer_path) {
                Ok(conn) => writer_loop(conn, rx),
                Err(e) => eprintln!("[db] writer thread failed to open DB: {e}"),
            })
            .map_err(|e| AppError::internal(format!("spawn writer thread: {e}")))?;

        Ok(Db { pool: Arc::new(ReaderPool::new(pool_conns)), writer_tx: tx })
    }

    // ------------------------------------------------------------------
    // Write path (through the writer thread)
    // ------------------------------------------------------------------

    /// Batched ingest for one user+device. Returns (inserted, merged,
    /// device_disabled). Awaits the flush, so counts are exact (worst case ~5 s
    /// latency by design). When the device is toggled off (`enabled = 0`), the
    /// batch is ignored entirely: nothing is inserted/merged/extended and the
    /// device row is left untouched — `device_disabled` comes back true.
    pub async fn ingest(&self, user_id: i64, device: DeviceSpec, events: Vec<RawEvent>) -> Result<(usize, usize, bool), AppError> {
        if events.is_empty() {
            return Ok((0, 0, false));
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        self.writer_tx
            .send(WriteOp::Ingest(IngestJob { user_id, device, events, reply: reply_tx }))
            .map_err(|_| AppError::internal("writer thread is gone"))?;
        reply_rx
            .await
            .map_err(|_| AppError::internal("writer thread dropped the reply"))?
            .map_err(write_err)
    }

    /// Fire-and-forget `last_used_ms` update (batched with the next flush).
    pub fn touch_api_key(&self, key_id: i64, now_ms: i64) {
        let _ = self.writer_tx.send(WriteOp::Touch(TouchJob { key_id, now_ms }));
    }

    async fn immediate(&self, job: ImmediateJob) -> Result<Value, AppError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.writer_tx
            .send(WriteOp::Immediate(job, reply_tx))
            .map_err(|_| AppError::internal("writer thread is gone"))?;
        rx_of(reply_rx).await
    }

    pub async fn create_session(&self, token_hash: &str, user_id: i64, now_ms: i64, expires_ms: i64) -> Result<(), AppError> {
        self.immediate(ImmediateJob::CreateSession {
            token_hash: token_hash.to_string(),
            user_id,
            created_ms: now_ms,
            expires_ms,
        })
        .await?;
        Ok(())
    }

    pub async fn delete_session(&self, token_hash: &str) -> Result<bool, AppError> {
        let v = self.immediate(ImmediateJob::DeleteSession { token_hash: token_hash.to_string() }).await?;
        Ok(v["deleted"].as_bool().unwrap_or(false))
    }

    pub async fn create_user(&self, username: &str, password_hash: &str, role: &str) -> Result<i64, AppError> {
        let v = self
            .immediate(ImmediateJob::CreateUser {
                username: username.to_string(),
                password_hash: password_hash.to_string(),
                role: role.to_string(),
                created_ms: timeutil::now_ms(),
            })
            .await?;
        Ok(v["id"].as_i64().unwrap_or(0))
    }

    pub async fn set_user_password(&self, user_id: i64, password_hash: &str) -> Result<bool, AppError> {
        let v = self
            .immediate(ImmediateJob::SetUserPassword { user_id, password_hash: password_hash.to_string() })
            .await?;
        Ok(v["existed"].as_bool().unwrap_or(false))
    }

    pub async fn delete_user(&self, user_id: i64) -> Result<bool, AppError> {
        let v = self.immediate(ImmediateJob::DeleteUser { user_id }).await?;
        Ok(v["existed"].as_bool().unwrap_or(false))
    }

    pub async fn create_api_key(&self, user_id: i64, name: &str, key_hash: &str, prefix: &str) -> Result<i64, AppError> {
        let v = self
            .immediate(ImmediateJob::CreateApiKey {
                user_id,
                name: name.to_string(),
                key_hash: key_hash.to_string(),
                prefix: prefix.to_string(),
                created_ms: timeutil::now_ms(),
            })
            .await?;
        Ok(v["id"].as_i64().unwrap_or(0))
    }

    pub async fn delete_api_key(&self, user_id: i64, key_id: i64) -> Result<bool, AppError> {
        let v = self.immediate(ImmediateJob::DeleteApiKey { user_id, key_id }).await?;
        Ok(v["deleted"].as_bool().unwrap_or(false))
    }

    pub async fn replace_categories(&self, user_id: i64, cats: Vec<CategoryInsert>) -> Result<(), AppError> {
        self.immediate(ImmediateJob::ReplaceCategories { user_id, cats }).await?;
        Ok(())
    }

    pub async fn create_tag(&self, user_id: i64, name: &str, color: Option<&str>) -> Result<i64, AppError> {
        let v = self
            .immediate(ImmediateJob::CreateTag {
                user_id,
                name: name.to_string(),
                color: color.map(str::to_string),
            })
            .await?;
        Ok(v["id"].as_i64().unwrap_or(0))
    }

    pub async fn delete_tag(&self, user_id: i64, tag_id: i64) -> Result<bool, AppError> {
        let v = self.immediate(ImmediateJob::DeleteTag { user_id, tag_id }).await?;
        Ok(v["deleted"].as_bool().unwrap_or(false))
    }

    pub async fn attach_event_tag(&self, event_id: i64, tag_id: i64) -> Result<(), AppError> {
        self.immediate(ImmediateJob::AttachEventTag { event_id, tag_id }).await?;
        Ok(())
    }

    pub async fn create_goal(&self, user_id: i64, goal: GoalInsert) -> Result<i64, AppError> {
        let v = self
            .immediate(ImmediateJob::CreateGoal { goal, created_ms: timeutil::now_ms(), user_id })
            .await?;
        Ok(v["id"].as_i64().unwrap_or(0))
    }

    pub async fn update_goal(&self, user_id: i64, goal_id: i64, update: GoalUpdate) -> Result<bool, AppError> {
        let v = self.immediate(ImmediateJob::UpdateGoal { user_id, goal_id, update }).await?;
        Ok(v["existed"].as_bool().unwrap_or(false))
    }

    pub async fn delete_goal(&self, user_id: i64, goal_id: i64) -> Result<bool, AppError> {
        let v = self.immediate(ImmediateJob::DeleteGoal { user_id, goal_id }).await?;
        Ok(v["deleted"].as_bool().unwrap_or(false))
    }

    pub async fn upsert_settings(&self, user_id: i64, pairs: Vec<(String, String)>, retention_days: Option<i64>) -> Result<(), AppError> {
        self.immediate(ImmediateJob::UpsertSettings { user_id, pairs, retention_days }).await?;
        Ok(())
    }

    /// Retention purge: delete events that ended before `before_ms` for one user.
    pub async fn purge_user(&self, user_id: i64, before_ms: i64) -> Result<usize, AppError> {
        let v = self.immediate(ImmediateJob::PurgeUser { user_id, before_ms }).await?;
        Ok(v["purged"].as_i64().unwrap_or(0) as usize)
    }

    /// Delete sessions past expiry — called by the retention loop (§20.1 S16).
    pub async fn purge_expired_sessions(&self) -> Result<usize, AppError> {
        let v = self.immediate(ImmediateJob::PurgeExpiredSessions).await?;
        Ok(v["purged"].as_i64().unwrap_or(0) as usize)
    }

    /// Per-device tracking toggle. Returns false when the device isn the
    /// caller's (404 upstream). Disabled devices are ignored at ingest and
    /// excluded from analytics; their rows stay in the DB.
    pub async fn set_device_enabled(&self, user_id: i64, device_id: &str, enabled: bool) -> Result<bool, AppError> {
        let v = self
            .immediate(ImmediateJob::SetDeviceEnabled {
                user_id,
                device_id: device_id.to_string(),
                enabled,
            })
            .await?;
        Ok(v["existed"].as_bool().unwrap_or(false))
    }

    /// Seed the default category presets for one user — ONLY when they have no
    /// category rules and were never seeded before (settings marker), so user
    /// edits/deletions are never overwritten. Idempotent; returns how many
    /// preset rows were inserted (0 = untouched).
    pub async fn seed_default_categories(&self, user_id: i64) -> Result<usize, AppError> {
        let v = self.immediate(ImmediateJob::SeedDefaultCategories { user_id }).await?;
        Ok(v["seeded"].as_i64().unwrap_or(0) as usize)
    }

    // ------------------------------------------------------------------
    // Read path (pooled reader connections — never blocks writes)
    // ------------------------------------------------------------------

    fn with_reader<F, T>(&self, f: F) -> Result<T, AppError>
    where
        F: FnOnce(&Connection) -> rusqlite::Result<T>,
    {
        let guard = self.pool.acquire();
        f(guard.conn()).map_err(AppError::from_sqlite)
    }

    pub fn count_users(&self) -> Result<i64, AppError> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare("SELECT COUNT(*) FROM users")?;
            stmt.query_row([], |r| r.get::<_, i64>(0))
        })
    }

    pub fn user_by_username(&self, username: &str) -> Result<Option<UserRow>, AppError> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare("SELECT id, username, password_hash, role FROM users WHERE username = ?1")?;
            stmt.query_row(params![username], |r| {
                Ok(UserRow {
                    id: r.get(0)?,
                    username: r.get(1)?,
                    password_hash: r.get(2)?,
                    role: r.get(3)?,
                })
            })
            .optional()
        })
    }

    pub fn user_by_id(&self, id: i64) -> Result<Option<UserRow>, AppError> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare("SELECT id, username, password_hash, role FROM users WHERE id = ?1")?;
            stmt.query_row(params![id], |r| {
                Ok(UserRow {
                    id: r.get(0)?,
                    username: r.get(1)?,
                    password_hash: r.get(2)?,
                    role: r.get(3)?,
                })
            })
            .optional()
        })
    }

    /// (id, name, prefix, created_ms, last_used_ms) — never the key hash/secret.
    pub fn list_api_keys(&self, user_id: i64) -> Result<Vec<(i64, String, String, i64, Option<i64>)>, AppError> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, name, prefix, created_ms, last_used_ms FROM api_keys WHERE user_id = ?1 ORDER BY id",
            )?;
            let rows = stmt
                .query_map(params![user_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// (id, retention_days) for every user — drives the nightly purge job.
    pub fn retention_list(&self) -> Result<Vec<(i64, i64)>, AppError> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare("SELECT id, retention_days FROM users ORDER BY id")?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// Resolve a session token hash → (user_id, username, role), expiry-checked.
    pub fn resolve_session(&self, token_hash: &str) -> Result<Option<(i64, String, String)>, AppError> {
        let now = timeutil::now_ms();
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(
                "SELECT s.user_id, u.username, u.role FROM sessions s \
                 JOIN users u ON u.id = s.user_id \
                 WHERE s.token_hash = ?1 AND s.expires_ms > ?2",
            )?;
            stmt.query_row(params![token_hash, now], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()
        })
    }

    /// Resolve an API key hash → (key_id, user_id, username, role).
    pub fn resolve_api_key(&self, key_hash: &str) -> Result<Option<(i64, i64, String, String)>, AppError> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(
                "SELECT k.id, k.user_id, u.username, u.role FROM api_keys k \
                 JOIN users u ON u.id = k.user_id WHERE k.key_hash = ?1",
            )?;
            stmt.query_row(params![key_hash], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).optional()
        })
    }

    /// Admin user list — metadata only, never personal data (§5.2).
    pub fn list_users(&self) -> Result<Vec<UserMeta>, AppError> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(
                "SELECT u.id, u.username, u.role, u.created_ms, \
                        (SELECT COUNT(*) FROM devices d WHERE d.user_id = u.id), \
                        (SELECT MAX(last_seen_ms) FROM devices d WHERE d.user_id = u.id) \
                 FROM users u ORDER BY u.id",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(UserMeta {
                        id: r.get(0)?,
                        username: r.get(1)?,
                        role: r.get(2)?,
                        created_ms: r.get(3)?,
                        device_count: r.get(4)?,
                        last_seen_ms: r.get(5)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    pub fn list_devices(&self, user_id: i64) -> Result<Vec<DeviceRow>, AppError> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, hostname, os, last_seen_ms, COALESCE(enabled, 1), timezone_offset_min, tz_name \
                 FROM devices WHERE user_id = ?1 ORDER BY last_seen_ms DESC",
            )?;
            let rows = stmt
                .query_map(params![user_id], |r| {
                    Ok(DeviceRow {
                        id: r.get(0)?,
                        hostname: r.get(1)?,
                        os: r.get(2)?,
                        last_seen_ms: r.get(3)?,
                        enabled: r.get::<_, i64>(4)? != 0,
                        tz_offset_min: r.get(5)?,
                        tz_name: r.get(6)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// Resolve the UTC offset (ms) that day boundaries should follow for a read:
    /// - `device` filter set → THAT device's shipped `timezone_offset_min`
    ///   (server-local when the device never reported its clock).
    /// - merged view → user setting `timezone_offset_min`, else the single-device
    ///   tz when exactly one device has data, else server-local.
    pub fn resolve_offset_ms(&self, user_id: i64, device: Option<&str>, settings: &UserSettings) -> i64 {
        let local = timeutil::local_offset_ms();

        if let Some(dev_id) = device {
            // No row or NULL column → None (server-local fallback upstream).
            let tz: Option<i64> = self
                .with_reader(|conn| {
                    conn.query_row(
                        "SELECT timezone_offset_min FROM devices WHERE user_id = ?1 AND id = ?2",
                        params![user_id, dev_id],
                        |r| r.get::<_, Option<i64>>(0),
                    )
                    .optional()
                    .map(|row| row.flatten())
                })
                .unwrap_or(None);
            return tz.map(|m| m * 60_000).unwrap_or(local);
        }

        if let Some(m) = settings.tz_offset_min {
            return m * 60_000;
        }

        // Exactly one device with data → follow that device's clock.
        let row: Option<(i64, Option<i64>)> = self
            .with_reader(|conn| {
                conn.query_row(
                    "SELECT COUNT(*), MIN(d.timezone_offset_min) FROM \
                     (SELECT DISTINCT device_id FROM events WHERE user_id = ?1) x \
                     JOIN devices d ON d.user_id = ?1 AND d.id = x.device_id",
                    params![user_id],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?)),
                )
                .optional()
            })
            .unwrap_or(None);
        match row {
            Some((1, Some(m))) => m * 60_000,
            _ => local,
        }
    }

    pub fn get_settings(&self, user_id: i64) -> Result<UserSettings, AppError> {
        self.with_reader(|conn| {
            let retention_days: i64 = conn
                .query_row("SELECT retention_days FROM users WHERE id = ?1", params![user_id], |r| r.get(0))
                .optional()?
                .unwrap_or(DEFAULT_RETENTION_DAYS);

            let mut stmt = conn.prepare("SELECT key, value FROM settings WHERE user_id = ?1")?;
            let mut map = std::collections::HashMap::new();
            let rows = stmt.query_map(params![user_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            for row in rows {
                let (k, v) = row?;
                map.insert(k, v);
            }

            let idle_threshold_secs = map
                .get("idle_threshold_secs")
                .and_then(|v| v.parse().ok())
                .unwrap_or(DEFAULT_IDLE_THRESHOLD_SECS);
            let day_start_hour = map
                .get("day_start_hour")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(0)
                .clamp(0, 23);
            let paused = map.get("paused").map(|v| v == "true").unwrap_or(false);
            let pause_until_ms = map.get("pause_until_ms").and_then(|v| v.parse().ok()).unwrap_or(0);
            // Nullable user-chosen offset for the merged default view; empty or
            // out-of-range values count as unset (NULL → single-device/server-local).
            let tz_offset_min = map
                .get("timezone_offset_min")
                .and_then(|v| v.parse::<i64>().ok())
                .filter(|m| (-720..=840).contains(m));

            Ok(UserSettings { retention_days, idle_threshold_secs, day_start_hour, paused, pause_until_ms, tz_offset_min })
        })
    }

    pub fn list_categories(&self, user_id: i64) -> Result<Vec<CategoryRow>, AppError> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, name, color, priority, match_field, match_type, pattern, productivity \
                 FROM categories WHERE user_id = ?1 ORDER BY priority ASC, id ASC",
            )?;
            let rows = stmt
                .query_map(params![user_id], |r| {
                    Ok(CategoryRow {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        color: r.get(2)?,
                        priority: r.get(3)?,
                        match_field: r.get(4)?,
                        match_type: r.get(5)?,
                        pattern: r.get(6)?,
                        productivity: r.get(7)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    pub fn list_tags(&self, user_id: i64) -> Result<Vec<TagRow>, AppError> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare("SELECT id, name, color FROM tags WHERE user_id = ?1 ORDER BY id")?;
            let rows = stmt
                .query_map(params![user_id], |r| Ok(TagRow { id: r.get(0)?, name: r.get(1)?, color: r.get(2)? }))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    pub fn list_goals(&self, user_id: i64) -> Result<Vec<GoalRow>, AppError> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, name, direction, target_ms, target_kind, target_ref, schedule, created_ms \
                 FROM goals WHERE user_id = ?1 ORDER BY id",
            )?;
            let rows = stmt
                .query_map(params![user_id], |r| {
                    Ok(GoalRow {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        direction: r.get(2)?,
                        target_ms: r.get(3)?,
                        target_kind: r.get(4)?,
                        target_ref: r.get(5)?,
                        schedule: r.get(6)?,
                        created_ms: r.get(7)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    pub fn event_belongs_to_user(&self, event_id: i64, user_id: i64) -> Result<bool, AppError> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare("SELECT COUNT(*) FROM events WHERE id = ?1 AND user_id = ?2")?;
            let n: i64 = stmt.query_row(params![event_id, user_id], |r| r.get(0))?;
            Ok(n > 0)
        })
    }

    pub fn tag_belongs_to_user(&self, tag_id: i64, user_id: i64) -> Result<bool, AppError> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare("SELECT COUNT(*) FROM tags WHERE id = ?1 AND user_id = ?2")?;
            let n: i64 = stmt.query_row(params![tag_id, user_id], |r| r.get(0))?;
            Ok(n > 0)
        })
    }

    /// Distinct (bucket id, type) pairs for a user — for /info.
    pub fn list_buckets(&self, user_id: i64) -> Result<Vec<(String, String)>, AppError> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare("SELECT DISTINCT id, type FROM buckets WHERE user_id = ?1 ORDER BY id")?;
            let rows = stmt
                .query_map(params![user_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?.unwrap_or_default())))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// Most recent events (any bucket), newest first — for /current.
    /// Single statement; `?2 IS NULL OR device_id = ?2` makes the device
    /// filter optional without branching. Events from disabled devices are
    /// excluded (they don't count toward anything while toggled off).
    pub fn recent_events(&self, user_id: i64, device: Option<&str>, limit: i64) -> Result<Vec<EventRow>, AppError> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, bucket_id, device_id, starttime_ms, endtime_ms, data FROM events \
                 WHERE user_id = ?1 AND (?2 IS NULL OR device_id = ?2) \
                   AND device_id IN (SELECT id FROM devices WHERE user_id = ?1 AND COALESCE(enabled, 1) = 1) \
                 ORDER BY starttime_ms DESC, id DESC LIMIT ?3",
            )?;
            let rows = stmt
                .query_map(params![user_id, device, limit], row_to_event)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// All events overlapping [start_ms, end_ms] for one user, clipped to the
    /// range, oldest first. Optional device filter. The backbone of the
    /// row-level analytics paths (timeline, category-filtered summaries).
    /// Events from DISABLED devices are excluded — a toggled-off device's
    /// existing rows stop counting toward summaries/analytics until re-enabled
    /// (rows are never deleted; disabling only gates ingest + reads).
    ///
    /// ZERO-duration (open-segment) rows are KEPT (§20.1 S1): the agent's
    /// emission model stores an open window/afk segment with duration 0 until
    /// it closes; analytics extends them at query time (see
    /// `analytics::extend_open_segments`) instead of dropping them here.
    pub fn events_in_range(&self, user_id: i64, start_ms: i64, end_ms: i64, device: Option<&str>) -> Result<Vec<EventRow>, AppError> {
        self.with_reader(|conn| Ok(events_in_range_core(conn, user_id, start_ms, end_ms, device, None)?.0))
    }

    /// Like [`Db::events_in_range`] but bounded to `limit` rows (earliest
    /// first), reporting whether the range held MORE than the cap (§20.1 S6 —
    /// keeps large exports from materializing unbounded result sets).
    pub fn events_in_range_limited(
        &self,
        user_id: i64,
        start_ms: i64,
        end_ms: i64,
        device: Option<&str>,
        limit: i64,
    ) -> Result<(Vec<EventRow>, bool), AppError> {
        self.with_reader(|conn| events_in_range_core(conn, user_id, start_ms, end_ms, device, Some(limit)))
    }

    /// device_id → last_seen_ms for one user — caps how far an open segment may
    /// be extended in analytics (§20.1 S1: a device that went offline stops
    /// contributing at its last report).
    pub fn device_last_seen(&self, user_id: i64) -> Result<HashMap<String, i64>, AppError> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare("SELECT id, last_seen_ms FROM devices WHERE user_id = ?1")?;
            let rows = stmt
                .query_map(params![user_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows.into_iter().collect())
        })
    }

    // ---------------------------------------------------------------------------
    // NOTE (§20.1 S13): the former SQL-side GROUP BY "fast paths"
    // (sum_active / sum_idle / group_by_app / group_by_site / group_by_device /
    // group_by_day_totals) were DEAD — every analytics handler computes
    // row-level aggregation in Rust (idle clipping + per-device cancel-out +
    // category rules are interval math SQL cannot express), so those unclipped
    // SQL shortcuts could never be correct. They are deleted; the range reads
    // above ([`Db::events_in_range`] / [`Db::events_in_range_limited`]) are the
    // single source.
    // ---------------------------------------------------------------------------
}

/// Shared range-read core: overlapping rows, clipped to the range, oldest
/// first, optional device filter + optional row cap. Fetching `limit + 1` rows
/// detects truncation exactly. Zero-duration (open-segment) rows are kept.
fn events_in_range_core(
    conn: &Connection,
    user_id: i64,
    start_ms: i64,
    end_ms: i64,
    device: Option<&str>,
    limit: Option<i64>,
) -> rusqlite::Result<(Vec<EventRow>, bool)> {
    const BASE: &str = "SELECT id, bucket_id, device_id, starttime_ms, endtime_ms, data FROM events \
         WHERE user_id = ?1 AND starttime_ms <= ?2 AND endtime_ms >= ?3 \
           AND (?4 IS NULL OR device_id = ?4) \
           AND device_id IN (SELECT id FROM devices WHERE user_id = ?1 AND COALESCE(enabled, 1) = 1) \
         ORDER BY starttime_ms ASC, id ASC";
    let sql = match limit {
        Some(_) => format!("{BASE} LIMIT ?5"),
        None => BASE.to_string(),
    };
    let mut stmt = conn.prepare(&sql)?;
    let mut p: Vec<types::Value> = vec![
        types::Value::Integer(user_id),
        types::Value::Integer(end_ms),
        types::Value::Integer(start_ms),
        match device {
            Some(d) => types::Value::Text(d.to_string()),
            None => types::Value::Null,
        },
    ];
    if let Some(l) = limit {
        p.push(types::Value::Integer(l + 1));
    }

    let mut rows = stmt.query(rusqlite::params_from_iter(p.iter()))?;
    let mut out = Vec::new();
    while let Some(ev) = rows.next()? {
        out.push(row_to_event(ev)?);
    }

    let truncated = match limit {
        Some(l) if out.len() as i64 > l => {
            out.truncate(l as usize);
            true
        }
        _ => false,
    };

    for ev in &mut out {
        let s = ev.starttime_ms.max(start_ms);
        let e = ev.endtime_ms.min(end_ms);
        ev.starttime_ms = s;
        ev.endtime_ms = e;
    }
    Ok((out, truncated))
}

/// Writer-thread replies carry plain strings; map them onto the error contract
/// (UNIQUE violations → 409 Conflict so duplicate usernames/keys behave).
fn write_err(msg: String) -> AppError {
    if msg.contains("UNIQUE constraint failed") {
        AppError::Conflict(msg)
    } else {
        AppError::Internal(format!("database error: {msg}"))
    }
}

async fn rx_of(rx: oneshot::Receiver<Result<Value, String>>) -> Result<Value, AppError> {
    rx.await
        .map_err(|_| AppError::internal("writer thread dropped the reply"))?
        .map_err(write_err)
}

fn row_to_event(r: &rusqlite::Row) -> rusqlite::Result<EventRow> {
    let data_str: String = r.get(5)?;
    let data: Value = serde_json::from_str(&data_str).unwrap_or(Value::Null);
    Ok(EventRow {
        id: r.get(0)?,
        bucket_id: r.get(1)?,
        device_id: r.get(2)?,
        starttime_ms: r.get(3)?,
        endtime_ms: r.get(4)?,
        data,
    })
}

/// Translate a SQLite open failure into an ACTIONABLE error: names the exact
/// path, whether its directory exists, and whether this process can write to
/// it (plus, when the DB file itself exists but isn't openable read/write).
/// The classic container/TrueNAS failure is a host bind mount owned by root
/// while the process runs as a non-root UID — raw SQLite only says "unable to
/// open database file", hiding the ACL problem. Pure diagnostics: never
/// resets, truncates, or overwrites anything.
fn open_error(path: &Path, err: rusqlite::Error) -> AppError {
    let mut msg = format!("cannot open database {}: {err}", path.display());

    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            match fs::metadata(dir) {
                Ok(md) if md.is_dir() => match probe_writable(dir) {
                    Ok(()) => msg.push_str(&format!(
                        " — directory {} exists and IS writable by this process; \
                         check file-level ownership of the DB itself (and its -wal/-shm sidecars)",
                        dir.display()
                    )),
                    Err(io) => msg.push_str(&format!(
                        " — directory {} exists but is NOT writable by this process ({io}). \
                         Fix ownership/permissions on the HOST side (a chmod inside the container \
                         cannot change host ACLs), e.g. chown -R <uid>:<gid> {}",
                        dir.display(),
                        dir.display()
                    )),
                },
                Ok(_) => msg.push_str(&format!(" — {} is not a directory", dir.display())),
                Err(io) => msg.push_str(&format!(
                    " — data directory {} does not exist and could not be created ({io})",
                    dir.display()
                )),
            }
        }
    }

    // The DB file may exist but be owned by another user (or read-only):
    // opening it read/write here proves nothing is modified.
    if path.exists() {
        if let Err(io) = fs::OpenOptions::new().read(true).write(true).open(path) {
            msg.push_str(&format!(" — the DB file exists but cannot be opened read/write ({io})"));
        }
    }

    AppError::internal(msg)
}

/// Write-probe: create + remove a temp file in `dir` to test REAL writability
/// (metadata bits can lie on network/ACL mounts). Cleans up after itself.
fn probe_writable(dir: &Path) -> std::io::Result<()> {
    use std::io::Write;
    let probe = dir.join(format!(".write-probe-{}.tmp", std::process::id()));
    let mut f = fs::OpenOptions::new().write(true).create_new(true).open(&probe)?;
    f.write_all(b"probe")?;
    drop(f);
    let _ = fs::remove_file(&probe);
    Ok(())
}

fn apply_pragmas(conn: &Connection, cache_kb: i32) -> rusqlite::Result<()> {
    conn.execute_batch(&format!(
        "PRAGMA journal_mode = WAL; \
         PRAGMA synchronous = NORMAL; \
         PRAGMA cache_size = {cache_kb}; \
         PRAGMA foreign_keys = ON;",
    ))?;
    Ok(())
}

fn init_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS users ( \
             id INTEGER PRIMARY KEY AUTOINCREMENT, \
             username TEXT NOT NULL UNIQUE, \
             password_hash TEXT NOT NULL, \
             role TEXT NOT NULL DEFAULT 'user' CHECK(role IN ('admin','user')), \
             created_ms INTEGER NOT NULL, \
             retention_days INTEGER NOT NULL DEFAULT 90 \
         ); \
         CREATE TABLE IF NOT EXISTS sessions ( \
             token_hash TEXT PRIMARY KEY, \
             user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE, \
             created_ms INTEGER NOT NULL, \
             expires_ms INTEGER NOT NULL \
         ); \
         CREATE INDEX IF NOT EXISTS idx_sessions_user ON sessions(user_id); \
         CREATE TABLE IF NOT EXISTS api_keys ( \
             id INTEGER PRIMARY KEY AUTOINCREMENT, \
             user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE, \
             name TEXT NOT NULL, \
             key_hash TEXT NOT NULL UNIQUE, \
             prefix TEXT NOT NULL, \
             created_ms INTEGER NOT NULL, \
             last_used_ms INTEGER \
         ); \
         CREATE TABLE IF NOT EXISTS devices ( \
             user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE, \
             id TEXT NOT NULL, \
             hostname TEXT, \
             os TEXT, \
             last_seen_ms INTEGER NOT NULL, \
             created_ms INTEGER NOT NULL, \
             enabled INTEGER NOT NULL DEFAULT 1, \
             timezone_offset_min INTEGER, \
             tz_name TEXT, \
             PRIMARY KEY (user_id, id) \
         ); \
         CREATE TABLE IF NOT EXISTS buckets ( \
             user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE, \
             device_id TEXT NOT NULL, \
             id TEXT NOT NULL, \
             type TEXT, \
             created_ms INTEGER NOT NULL, \
             PRIMARY KEY (user_id, device_id, id) \
         ); \
         CREATE TABLE IF NOT EXISTS events ( \
             id INTEGER PRIMARY KEY AUTOINCREMENT, \
             bucket_id TEXT NOT NULL, \
             user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE, \
             device_id TEXT NOT NULL, \
             starttime_ms INTEGER NOT NULL, \
             endtime_ms INTEGER NOT NULL, \
             data TEXT NOT NULL \
         ); \
         CREATE INDEX IF NOT EXISTS idx_events_user_bucket_ts \
             ON events(user_id, bucket_id, starttime_ms DESC, endtime_ms); \
          CREATE INDEX IF NOT EXISTS idx_events_user_end \
              ON events(user_id, endtime_ms); \
         CREATE TABLE IF NOT EXISTS categories ( \
             id INTEGER PRIMARY KEY AUTOINCREMENT, \
             user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE, \
             name TEXT NOT NULL, \
             color TEXT NOT NULL DEFAULT '#8b5cf6', \
             priority INTEGER NOT NULL DEFAULT 0, \
             match_field TEXT NOT NULL CHECK(match_field IN ('app','exe','title','domain','url_path')), \
             match_type TEXT NOT NULL CHECK(match_type IN ('exact','contains','regex')), \
             pattern TEXT NOT NULL, \
             productivity TEXT CHECK(productivity IS NULL OR productivity IN ('focus','neutral','distracting')) \
         ); \
         CREATE TABLE IF NOT EXISTS tags ( \
             id INTEGER PRIMARY KEY AUTOINCREMENT, \
             user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE, \
             name TEXT NOT NULL, \
             color TEXT, \
             UNIQUE(user_id, name) \
         ); \
         CREATE TABLE IF NOT EXISTS event_tags ( \
             event_id INTEGER NOT NULL REFERENCES events(id) ON DELETE CASCADE, \
             tag_id INTEGER NOT NULL REFERENCES tags(id) ON DELETE CASCADE, \
             PRIMARY KEY (event_id, tag_id) \
         ); \
         CREATE TABLE IF NOT EXISTS goals ( \
             id INTEGER PRIMARY KEY AUTOINCREMENT, \
             user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE, \
             name TEXT NOT NULL, \
             direction TEXT NOT NULL CHECK(direction IN ('more','less')), \
             target_ms INTEGER NOT NULL CHECK(target_ms >= 0), \
             target_kind TEXT NOT NULL CHECK(target_kind IN ('category','app','site','total')), \
             target_ref TEXT, \
             schedule TEXT, \
             created_ms INTEGER NOT NULL \
         ); \
         CREATE TABLE IF NOT EXISTS settings ( \
             user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE, \
             key TEXT NOT NULL, \
             value TEXT NOT NULL, \
             PRIMARY KEY (user_id, key) \
         );",
    )?;
    migrate_columns(conn)?;
    Ok(())
}

/// Column migrations for LEGACY databases (§20.1 S8). SQLite has no
/// `ADD COLUMN IF NOT EXISTS`, so each missing column is added via
/// `PRAGMA table_info`. TABLE-DRIVEN: a future column only needs a new entry
/// here (e.g. `categories.productivity` predates this list — old DBs created
/// before the productivity column existed get it migrated too). Idempotent —
/// fresh DBs already declare every column.
const COLUMN_MIGRATIONS: &[(&str, &str, &str)] = &[
    ("devices", "enabled", "ALTER TABLE devices ADD COLUMN enabled INTEGER NOT NULL DEFAULT 1"),
    ("devices", "timezone_offset_min", "ALTER TABLE devices ADD COLUMN timezone_offset_min INTEGER"),
    ("devices", "tz_name", "ALTER TABLE devices ADD COLUMN tz_name TEXT"),
    ("categories", "productivity", "ALTER TABLE categories ADD COLUMN productivity TEXT"),
];

fn migrate_columns(conn: &Connection) -> rusqlite::Result<()> {
    let mut cols_by_table: HashMap<&'static str, Vec<String>> = HashMap::new();
    for (table, column, alter) in COLUMN_MIGRATIONS {
        if !cols_by_table.contains_key(table) {
            let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
            let cols: Vec<String> = stmt.query_map([], |r| r.get::<_, String>(1))?.flatten().collect();
            cols_by_table.insert(table, cols);
        }
        if !cols_by_table[table].iter().any(|c| c == column) {
            conn.execute(alter, [])?;
        }
    }
    Ok(())
}

fn open_writer(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    apply_pragmas(&conn, WRITER_CACHE_KB)?;
    init_schema(&conn)?;
    conn.busy_timeout(Duration::from_secs(10))?;
    Ok(conn)
}

// ---------------------------------------------------------------------------
// Writer thread
// ---------------------------------------------------------------------------

fn prepare_writer_stmts<'c>(conn: &'c Connection) -> rusqlite::Result<WriteStmts<'c>> {
    Ok(WriteStmts {
        device_upsert: conn.prepare(
            "INSERT INTO devices(user_id, id, hostname, os, last_seen_ms, created_ms, timezone_offset_min, tz_name) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
             ON CONFLICT(user_id, id) DO UPDATE SET \
               hostname = COALESCE(excluded.hostname, devices.hostname), \
               os = COALESCE(excluded.os, devices.os), \
               last_seen_ms = excluded.last_seen_ms, \
               timezone_offset_min = COALESCE(excluded.timezone_offset_min, devices.timezone_offset_min), \
               tz_name = COALESCE(excluded.tz_name, devices.tz_name)",
        )?,
        device_enabled: conn.prepare("SELECT enabled FROM devices WHERE user_id = ?1 AND id = ?2")?,
        device_enabled_update: conn.prepare("UPDATE devices SET enabled = ?3 WHERE user_id = ?1 AND id = ?2")?,
        bucket_insert: conn.prepare(
            "INSERT OR IGNORE INTO buckets(user_id, device_id, id, type, created_ms) VALUES(?1, ?2, ?3, ?4, ?5)",
        )?,
        // Merge lookup by EXACT (user, device, bucket, starttime_ms) equality
        // (§20.1 S4) — not "stream last row": out-of-order batches and
        // same-ts different-data streams still find their own row.
        event_at_ts: conn.prepare(
            "SELECT id, data FROM events \
             WHERE user_id = ?1 AND device_id = ?2 AND bucket_id = ?3 AND starttime_ms = ?4 ORDER BY id",
        )?,
        event_insert: conn.prepare(
            "INSERT INTO events(bucket_id, user_id, device_id, starttime_ms, endtime_ms, data) VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
        )?,
        event_extend: conn.prepare("UPDATE events SET endtime_ms = MAX(endtime_ms, ?2) WHERE id = ?1")?,
        // Late-detail merge: extend endtime to max AND adopt the richer data.
        event_enrich: conn.prepare("UPDATE events SET endtime_ms = MAX(endtime_ms, ?2), data = ?3 WHERE id = ?1")?,
        apikey_touch: conn.prepare("UPDATE api_keys SET last_used_ms = ?2 WHERE id = ?1")?,
        session_insert: conn.prepare(
            "INSERT INTO sessions(token_hash, user_id, created_ms, expires_ms) VALUES(?1, ?2, ?3, ?4)",
        )?,
        session_delete: conn.prepare("DELETE FROM sessions WHERE token_hash = ?1")?,
        // Password reset invalidates that user's sessions (§20.1 S3).
        session_delete_user: conn.prepare("DELETE FROM sessions WHERE user_id = ?1")?,
        session_purge_expired: conn.prepare("DELETE FROM sessions WHERE expires_ms < ?1")?,
        user_insert: conn.prepare("INSERT INTO users(username, password_hash, role, created_ms) VALUES(?1, ?2, ?3, ?4)")?,
        user_password_update: conn.prepare("UPDATE users SET password_hash = ?2 WHERE id = ?1")?,
        apikey_insert: conn.prepare(
            "INSERT INTO api_keys(user_id, name, key_hash, prefix, created_ms) VALUES(?1, ?2, ?3, ?4, ?5)",
        )?,
        apikey_delete: conn.prepare("DELETE FROM api_keys WHERE id = ?1 AND user_id = ?2")?,
        categories_delete_user: conn.prepare("DELETE FROM categories WHERE user_id = ?1")?,
        category_insert: conn.prepare(
            "INSERT INTO categories(user_id, name, color, priority, match_field, match_type, pattern, productivity) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?,
        tag_insert: conn.prepare("INSERT INTO tags(user_id, name, color) VALUES(?1, ?2, ?3)")?,
        tag_delete: conn.prepare("DELETE FROM tags WHERE id = ?1 AND user_id = ?2")?,
        event_tag_insert: conn.prepare("INSERT OR IGNORE INTO event_tags(event_id, tag_id) VALUES(?1, ?2)")?,
        goal_insert: conn.prepare(
            "INSERT INTO goals(user_id, name, direction, target_ms, target_kind, target_ref, schedule, created_ms) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?,
        goal_delete: conn.prepare("DELETE FROM goals WHERE id = ?1 AND user_id = ?2")?,
        setting_upsert: conn.prepare(
            "INSERT INTO settings(user_id, key, value) VALUES(?1, ?2, ?3) \
             ON CONFLICT(user_id, key) DO UPDATE SET value = excluded.value",
        )?,
        retention_update: conn.prepare("UPDATE users SET retention_days = ?2 WHERE id = ?1")?,
        purge_events: conn.prepare("DELETE FROM events WHERE user_id = ?1 AND endtime_ms < ?2")?,
    })
}

fn writer_loop(conn: Connection, rx: Receiver<WriteOp>) {
    let mut stmts = match prepare_writer_stmts(&conn) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[db] failed to prepare writer statements: {e}");
            return;
        }
    };

    let mut buf: Vec<WriteOp> = Vec::new();
    let mut buf_rows = 0usize;
    let mut batch_started: Option<Instant> = None;

    loop {
        let wait = match batch_started {
            Some(t) => FLUSH_INTERVAL.saturating_sub(t.elapsed()).max(Duration::from_millis(1)),
            None => FLUSH_INTERVAL,
        };
        let op = match rx.recv_timeout(wait) {
            Ok(op) => op,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Some(t) = batch_started {
                    if !buf.is_empty() && t.elapsed() >= FLUSH_INTERVAL {
                        flush_batch(&mut stmts, &conn, std::mem::take(&mut buf));
                        buf_rows = 0;
                        batch_started = None;
                    }
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if !buf.is_empty() {
                    flush_batch(&mut stmts, &conn, std::mem::take(&mut buf));
                }
                // Drain anything still queued so senders get an error, not a hang.
                for op in rx.try_iter() {
                    match op {
                        WriteOp::Ingest(job) => {
                            let _ = job.reply.send(Err("writer thread shutting down".to_string()));
                        }
                        WriteOp::Touch(_) => {}
                        WriteOp::Immediate(_, reply) => {
                            let _ = reply.send(Err("writer thread shutting down".to_string()));
                        }
                    }
                }
                break;
            }
        };

        match op {
            WriteOp::Ingest(job) => {
                if batch_started.is_none() {
                    batch_started = Some(Instant::now());
                }
                buf_rows += job.events.len();
                buf.push(WriteOp::Ingest(job));
                let due = batch_started.map(|t| t.elapsed() >= FLUSH_INTERVAL).unwrap_or(false);
                if buf_rows >= FLUSH_ROW_LIMIT || due {
                    flush_batch(&mut stmts, &conn, std::mem::take(&mut buf));
                    buf_rows = 0;
                    batch_started = None;
                }
            }
            WriteOp::Touch(t) => {
                if batch_started.is_none() {
                    batch_started = Some(Instant::now());
                }
                buf_rows += 1;
                buf.push(WriteOp::Touch(t));
            }
            WriteOp::Immediate(job, reply) => {
                // Never make an interactive op wait for the ingest buffer.
                if !buf.is_empty() {
                    flush_batch(&mut stmts, &conn, std::mem::take(&mut buf));
                    buf_rows = 0;
                    batch_started = None;
                }
                run_immediate(&mut stmts, &conn, job, reply);
            }
        }
    }
}

/// Commit one buffered batch (ingest + touch ops) in a single transaction.
/// Ingest replies are delivered only after the commit lands.
fn flush_batch(stmts: &mut WriteStmts<'_>, conn: &Connection, buf: Vec<WriteOp>) {
    if let Err(e) = conn.execute("BEGIN IMMEDIATE", []) {
        let msg = format!("transaction start failed: {e}");
        for op in buf {
            if let WriteOp::Ingest(job) = op {
                let _ = job.reply.send(Err(msg.clone()));
            }
        }
        return;
    }

    let mut deferred: Vec<(oneshot::Sender<Result<(usize, usize, bool), String>>, Result<(usize, usize, bool), String>)> = Vec::new();
    let mut tx_failed: Option<String> = None;

    for op in buf {
        if tx_failed.is_some() {
            if let WriteOp::Ingest(job) = op {
                let _ = job.reply.send(Err(tx_failed.clone().unwrap_or_else(|| "transaction aborted".to_string())));
            }
            continue;
        }
        match op {
            WriteOp::Ingest(job) => {
                let IngestJob { user_id, device, events, reply } = job;
                let result = ingest_batch(stmts, user_id, &device, &events).map_err(|e| e.to_string());
                if result.is_err() {
                    tx_failed = result.clone().err();
                }
                deferred.push((reply, result));
            }
            WriteOp::Touch(t) => {
                if let Err(e) = stmts.apikey_touch.execute(params![t.key_id, t.now_ms]) {
                    tx_failed = Some(e.to_string());
                }
            }
            WriteOp::Immediate(..) => {} // unreachable: immediates never enter the buffer
        }
    }

    match tx_failed {
        Some(msg) => {
            let _ = conn.execute("ROLLBACK", []);
            for (reply, _) in deferred {
                let _ = reply.send(Err(msg.clone()));
            }
        }
        None => match conn.execute("COMMIT", []) {
            Ok(_) => {
                for (reply, result) in deferred {
                    let _ = reply.send(result);
                }
            }
            Err(e) => {
                let _ = conn.execute("ROLLBACK", []);
                for (reply, _) in deferred {
                    let _ = reply.send(Err(format!("commit failed: {e}")));
                }
            }
        },
    }

    // Keep the WAL small (passive, never blocks writers).
    let _ = conn.execute("PRAGMA wal_checkpoint(PASSIVE)", []);
}

/// Heartbeat-merge ingest for one user+device batch. Returns (inserted, merged,
/// device_disabled). A DISABLED device is ignored entirely: no device upsert
/// (last_seen not extended), no bucket insert, no event insert/merge — the row
/// stays as-is and `device_disabled` comes back true so the handler can reply
/// `{inserted:0, merged:0, device_disabled:true}`. Unknown devices are treated
/// as enabled (first sight registers them).
///
/// Merge rules (§20.1 S4 — EXACT (user, device, bucket, starttime_ms) equality,
/// NOT "stream last row"): among the rows at that exact starttime, the first
/// whose `data` is IDENTICAL extends (end = max); the first whose `data` is
/// stored-data-plus-enrichment-keys (late detail/browser arrival) merges into
/// that row (end = max, richer data adopted). Nothing matching → insert.
/// This keeps out-of-order batches and same-ts different-data streams from
/// inserting duplicate rows (the old last-row lookup missed both).
fn ingest_batch(
    stmts: &mut WriteStmts<'_>,
    user_id: i64,
    device: &DeviceSpec,
    events: &[RawEvent],
) -> rusqlite::Result<(usize, usize, bool)> {
    let enabled: Option<i64> = stmts
        .device_enabled
        .query_row(params![user_id, device.id], |r| r.get(0))
        .optional()?;
    if enabled == Some(0) {
        return Ok((0, 0, true));
    }

    let now = timeutil::now_ms();
    // Local-clock info ships with every batch; COALESCE keeps previously-known
    // values when an older agent omits them (None → NULL → existing retained).
    stmts.device_upsert.execute(params![
        user_id,
        device.id,
        device.hostname,
        device.os,
        now,
        now,
        device.tz_offset_min,
        device.tz_name,
    ])?;

    let mut inserted = 0usize;
    let mut merged = 0usize;

    for ev in events {
        let (_, btype) = bucket_defaults(&ev.bucket);
        stmts.bucket_insert.execute(params![user_id, device.id, ev.bucket, btype, now])?;

        // Rows at the EXACT starttime of this event (same user+device+bucket).
        let candidates: Vec<(i64, String)> = stmts
            .event_at_ts
            .query_map(params![user_id, device.id, ev.bucket, ev.timestamp_ms], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        // Pinned merge: identical data → extend. Late enrichment arrival
        // (audit finding 5 + §20.1 S11): stored data PLUS detail/detail_kind/
        // browser keys → merge into the SAME row (end = max, richer data).
        let mut target: Option<(i64, bool)> = None; // (row id, enrich?)
        for (id, data) in &candidates {
            if *data == ev.data {
                target = Some((*id, false));
                break;
            }
            if data_plus_detail(data, &ev.data) {
                target = Some((*id, true));
                break;
            }
        }

        match target {
            Some((id, false)) => {
                stmts.event_extend.execute(params![id, ev.timestamp_ms + ev.duration_ms])?;
                merged += 1;
            }
            Some((id, true)) => {
                stmts.event_enrich.execute(params![id, ev.timestamp_ms + ev.duration_ms, ev.data])?;
                merged += 1;
            }
            None => {
                stmts.event_insert.execute(params![
                    ev.bucket,
                    user_id,
                    device.id,
                    ev.timestamp_ms,
                    ev.timestamp_ms + ev.duration_ms,
                    ev.data,
                ])?;
                inserted += 1;
            }
        }
    }

    Ok((inserted, merged, false))
}

/// Keys that may arrive LATE as enrichment and still merge into an existing row
/// (§20.1 S11): website detail (`detail`/`detail_kind`), `browser` (shipped by
/// extensions on web events) and `title` (media/video metadata that can arrive
/// after the first heartbeat — a late title must merge into the session row,
/// not insert a duplicate). Any future enrichment key joins this list —
/// everything else keeps the plain insert path.
const DETAIL_LIKE_KEYS: &[&str] = &["detail", "detail_kind", "browser", "title"];

/// True when `incoming` is the stored `data` JSON plus late-arriving enrichment
/// keys (DETAIL_LIKE_KEYS): every stored key appears in `incoming` with the
/// SAME value, and the only extra keys are enrichment keys. Anything else
/// (malformed/non-object JSON, a changed field, other extra keys) → false, so
/// the insert path handles it unchanged.
fn data_plus_detail(stored: &str, incoming: &str) -> bool {
    let old = match serde_json::from_str::<Value>(stored) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let new = match serde_json::from_str::<Value>(incoming) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let old_map = match old.as_object() {
        Some(m) => m,
        None => return false,
    };
    let new_map = match new.as_object() {
        Some(m) => m,
        None => return false,
    };
    for (key, val) in old_map {
        if new_map.get(key) != Some(val) {
            return false; // a stored field changed → not a detail arrival
        }
    }
    new_map.keys().all(|key| old_map.contains_key(key) || DETAIL_LIKE_KEYS.contains(&key.as_str()))
}

/// Run one immediate op in its own transaction; reply lands after commit.
fn run_immediate(stmts: &mut WriteStmts<'_>, conn: &Connection, job: ImmediateJob, reply: ImmediateReply) {
    if let Err(e) = conn.execute("BEGIN IMMEDIATE", []) {
        let _ = reply.send(Err(format!("transaction start failed: {e}")));
        return;
    }
    let result = exec_immediate(stmts, conn, job);
    match result {
        Ok(v) => match conn.execute("COMMIT", []) {
            Ok(_) => {
                let _ = reply.send(Ok(v));
            }
            Err(e) => {
                let _ = conn.execute("ROLLBACK", []);
                let _ = reply.send(Err(format!("commit failed: {e}")));
            }
        },
        Err(e) => {
            let _ = conn.execute("ROLLBACK", []);
            let _ = reply.send(Err(e.to_string()));
        }
    }
}

fn exec_immediate(stmts: &mut WriteStmts<'_>, conn: &Connection, job: ImmediateJob) -> rusqlite::Result<Value> {
    match job {
        ImmediateJob::CreateSession { token_hash, user_id, created_ms, expires_ms } => {
            stmts.session_purge_expired.execute(params![timeutil::now_ms()])?;
            stmts.session_insert.execute(params![token_hash, user_id, created_ms, expires_ms])?;
            Ok(json!({ "ok": true }))
        }
        ImmediateJob::DeleteSession { token_hash } => {
            let n = stmts.session_delete.execute(params![token_hash])?;
            Ok(json!({ "deleted": n > 0 }))
        }
        ImmediateJob::CreateUser { username, password_hash, role, created_ms } => {
            stmts.user_insert.execute(params![username, password_hash, role, created_ms])?;
            let id = conn.last_insert_rowid();
            // Out-of-the-box categorization: every new user gets the default
            // category presets (gated — a fresh user always qualifies).
            seed_presets_for_user(conn, stmts, id)?;
            Ok(json!({ "id": id }))
        }
        ImmediateJob::SetUserPassword { user_id, password_hash } => {
            let n = stmts.user_password_update.execute(params![user_id, password_hash])?;
            // §20.1 S3: a password reset invalidates that user's sessions — an
            // old token must not survive a credential change.
            let killed = stmts.session_delete_user.execute(params![user_id])?;
            Ok(json!({ "existed": n > 0, "sessions_invalidated": killed }))
        }
        ImmediateJob::DeleteUser { user_id } => {
            let exists: i64 = conn.query_row("SELECT COUNT(*) FROM users WHERE id = ?1", params![user_id], |r| r.get(0))?;
            if exists == 0 {
                return Ok(json!({ "existed": false }));
            }
            // Explicit cascade (FKs also ON DELETE CASCADE — belt and braces).
            conn.execute("DELETE FROM event_tags WHERE event_id IN (SELECT id FROM events WHERE user_id = ?1)", params![user_id])?;
            conn.execute("DELETE FROM events WHERE user_id = ?1", params![user_id])?;
            conn.execute("DELETE FROM sessions WHERE user_id = ?1", params![user_id])?;
            conn.execute("DELETE FROM api_keys WHERE user_id = ?1", params![user_id])?;
            conn.execute("DELETE FROM devices WHERE user_id = ?1", params![user_id])?;
            conn.execute("DELETE FROM buckets WHERE user_id = ?1", params![user_id])?;
            stmts.categories_delete_user.execute(params![user_id])?;
            conn.execute("DELETE FROM tags WHERE user_id = ?1", params![user_id])?;
            conn.execute("DELETE FROM goals WHERE user_id = ?1", params![user_id])?;
            conn.execute("DELETE FROM settings WHERE user_id = ?1", params![user_id])?;
            conn.execute("DELETE FROM users WHERE id = ?1", params![user_id])?;
            Ok(json!({ "existed": true }))
        }
        ImmediateJob::CreateApiKey { user_id, name, key_hash, prefix, created_ms } => {
            stmts.apikey_insert.execute(params![user_id, name, key_hash, prefix, created_ms])?;
            Ok(json!({ "id": conn.last_insert_rowid() }))
        }
        ImmediateJob::DeleteApiKey { user_id, key_id } => {
            let n = stmts.apikey_delete.execute(params![key_id, user_id])?;
            Ok(json!({ "deleted": n > 0 }))
        }
        ImmediateJob::ReplaceCategories { user_id, cats } => {
            stmts.categories_delete_user.execute(params![user_id])?;
            for c in &cats {
                stmts.category_insert.execute(params![
                    user_id,
                    c.name,
                    c.color,
                    c.priority,
                    c.match_field.as_str(),
                    c.match_type.as_str(),
                    c.pattern,
                    c.productivity,
                ])?;
            }
            Ok(json!({ "ok": true, "count": cats.len() }))
        }
        ImmediateJob::CreateTag { user_id, name, color } => {
            stmts.tag_insert.execute(params![user_id, name, color])?;
            Ok(json!({ "id": conn.last_insert_rowid() }))
        }
        ImmediateJob::DeleteTag { user_id, tag_id } => {
            let n = stmts.tag_delete.execute(params![tag_id, user_id])?;
            Ok(json!({ "deleted": n > 0 }))
        }
        ImmediateJob::AttachEventTag { event_id, tag_id } => {
            stmts.event_tag_insert.execute(params![event_id, tag_id])?;
            Ok(json!({ "ok": true }))
        }
        ImmediateJob::CreateGoal { user_id, goal, created_ms } => {
            stmts.goal_insert.execute(params![
                user_id,
                goal.name,
                goal.direction,
                goal.target_ms,
                goal.target_kind,
                goal.target_ref,
                goal.schedule,
                created_ms,
            ])?;
            Ok(json!({ "id": conn.last_insert_rowid() }))
        }
        ImmediateJob::UpdateGoal { user_id, goal_id, update } => {
            let exists: i64 = conn.query_row(
                "SELECT COUNT(*) FROM goals WHERE id = ?1 AND user_id = ?2",
                params![goal_id, user_id],
                |r| r.get(0),
            )?;
            if exists == 0 {
                return Ok(json!({ "existed": false }));
            }
            let mut sets: Vec<&str> = Vec::new();
            let mut vals: Vec<types::Value> = Vec::new();
            if let Some(v) = update.name {
                sets.push("name = ?");
                vals.push(types::Value::Text(v));
            }
            if let Some(v) = update.direction {
                sets.push("direction = ?");
                vals.push(types::Value::Text(v));
            }
            if let Some(v) = update.target_ms {
                sets.push("target_ms = ?");
                vals.push(types::Value::Integer(v));
            }
            if let Some(v) = update.target_kind {
                sets.push("target_kind = ?");
                vals.push(types::Value::Text(v));
            }
            if let Some(v) = update.target_ref {
                sets.push("target_ref = ?");
                vals.push(types::Value::Text(v));
            }
            if let Some(v) = update.schedule {
                sets.push("schedule = ?");
                vals.push(types::Value::Text(v));
            }
            if !sets.is_empty() {
                let sql = format!("UPDATE goals SET {} WHERE id = ? AND user_id = ?", sets.join(", "));
                vals.push(types::Value::Integer(goal_id));
                vals.push(types::Value::Integer(user_id));
                let mut stmt = conn.prepare(&sql)?;
                stmt.execute(rusqlite::params_from_iter(vals.iter()))?;
            }
            Ok(json!({ "existed": true }))
        }
        ImmediateJob::DeleteGoal { user_id, goal_id } => {
            let n = stmts.goal_delete.execute(params![goal_id, user_id])?;
            Ok(json!({ "deleted": n > 0 }))
        }
        ImmediateJob::UpsertSettings { user_id, pairs, retention_days } => {
            for (k, v) in &pairs {
                stmts.setting_upsert.execute(params![user_id, k, v])?;
            }
            if let Some(days) = retention_days {
                stmts.retention_update.execute(params![user_id, days])?;
            }
            Ok(json!({ "ok": true }))
        }
        ImmediateJob::PurgeUser { user_id, before_ms } => {
            let n = stmts.purge_events.execute(params![user_id, before_ms])?;
            Ok(json!({ "purged": n }))
        }
        ImmediateJob::PurgeExpiredSessions => {
            let n = stmts.session_purge_expired.execute(params![timeutil::now_ms()])?;
            Ok(json!({ "purged": n }))
        }
        ImmediateJob::SetDeviceEnabled { user_id, device_id, enabled } => {
            let n = stmts.device_enabled_update.execute(params![user_id, device_id, enabled as i64])?;
            Ok(json!({ "existed": n > 0 }))
        }
        ImmediateJob::SeedDefaultCategories { user_id } => {
            let seeded = seed_presets_for_user(conn, stmts, user_id)?;
            Ok(json!({ "seeded": seeded }))
        }
    }
}

/// Settings marker that records "default presets were seeded for this user" —
/// keeps seeding idempotent across restarts and prevents re-seeding after a
/// user intentionally deletes their rule set (never overwrite user edits).
const PRESETS_MARKER_KEY: &str = "categories_seeded";

/// Insert the default category presets for `user_id` ONLY when they have zero
/// categories AND no seed marker yet. Returns the number of rows inserted
/// (0 = untouched). Runs inside the caller's transaction.
fn seed_presets_for_user(conn: &Connection, stmts: &mut WriteStmts<'_>, user_id: i64) -> rusqlite::Result<usize> {
    let existing: i64 = conn.query_row("SELECT COUNT(*) FROM categories WHERE user_id = ?1", params![user_id], |r| r.get(0))?;
    if existing > 0 {
        return Ok(0); // user has rules — never touch them.
    }
    let marked: Option<String> = conn
        .query_row(
            "SELECT value FROM settings WHERE user_id = ?1 AND key = ?2",
            params![user_id, PRESETS_MARKER_KEY],
            |r| r.get(0),
        )
        .optional()?;
    if marked.is_some() {
        return Ok(0); // already seeded once (user may have deleted the rules on purpose).
    }

    let mut seeded = 0usize;
    for p in crate::categories::default_presets() {
        stmts.category_insert.execute(params![
            user_id,
            p.name,
            p.color,
            p.priority,
            p.match_field.as_str(),
            p.match_type.as_str(),
            p.pattern,
            p.productivity,
        ])?;
        seeded += 1;
    }
    stmts.setting_upsert.execute(params![user_id, PRESETS_MARKER_KEY, "1"])?;
    Ok(seeded)
}

// ---------------------------------------------------------------------------
// Tests: heartbeat merge + per-user scoping isolation
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    fn test_db(name: &str) -> (Db, PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "activity-timer-server-test-{}-{}-{}.db",
            name,
            std::process::id(),
            COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        remove_db_files(&path);
        let db = Db::open(&path).expect("open test db");
        (db, path)
    }

    fn remove_db_files(path: &Path) {
        let _ = fs::remove_file(path);
        let _ = fs::remove_file(format!("{}-wal", path.display()));
        let _ = fs::remove_file(format!("{}-shm", path.display()));
    }

    fn ev(bucket: &str, ts: i64, dur: i64, data: &str) -> RawEvent {
        RawEvent { bucket: bucket.to_string(), timestamp_ms: ts, duration_ms: dur, data: data.to_string() }
    }

    fn dev(id: &str) -> DeviceSpec {
        DeviceSpec {
            id: id.to_string(),
            hostname: Some("testpc".into()),
            os: Some("windows".into()),
            tz_offset_min: None,
            tz_name: None,
        }
    }

    fn dev_tz(id: &str, tz_offset_min: i32, tz_name: &str) -> DeviceSpec {
        DeviceSpec {
            id: id.to_string(),
            hostname: Some("testpc".into()),
            os: Some("windows".into()),
            tz_offset_min: Some(tz_offset_min),
            tz_name: Some(tz_name.into()),
        }
    }

    #[tokio::test]
    async fn heartbeat_merge_extends_last_event() {
        let (db, path) = test_db("merge");
        let u1 = db.create_user("u1", "hash", "user").await.unwrap();
        assert_eq!(u1, 1);

        // First event: inserted.
        let (ins, mer, dis) = db
            .ingest(1, dev("d1"), vec![ev("aw-watcher-window", 1000, 500, r#"{"app":"Chrome","title":"t"}"#)])
            .await
            .unwrap();
        assert_eq!((ins, mer, dis), (1, 0, false));

        // Same ts + same data, longer duration → merged, endtime extended.
        let (ins, mer, dis) = db
            .ingest(1, dev("d1"), vec![ev("aw-watcher-window", 1000, 2500, r#"{"app":"Chrome","title":"t"}"#)])
            .await
            .unwrap();
        assert_eq!((ins, mer, dis), (0, 1, false));

        // Same ts + same data, SHORTER duration → merged but keeps max.
        let (ins, mer, dis) = db
            .ingest(1, dev("d1"), vec![ev("aw-watcher-window", 1000, 100, r#"{"app":"Chrome","title":"t"}"#)])
            .await
            .unwrap();
        assert_eq!((ins, mer, dis), (0, 1, false));

        let recent = db.recent_events(1, None, 10).unwrap();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].starttime_ms, 1000);
        assert_eq!(recent[0].endtime_ms, 3500); // max(500, 2500, 100) + start

        // Different data at same ts → new row inserted.
        let (ins, mer, dis) = db
            .ingest(1, dev("d1"), vec![ev("aw-watcher-window", 1000, 300, r#"{"app":"Firefox","title":"t"}"#)])
            .await
            .unwrap();
        assert_eq!((ins, mer, dis), (1, 0, false));

        // Different ts, same data → new row inserted.
        let (ins, mer, dis) = db
            .ingest(1, dev("d1"), vec![ev("aw-watcher-window", 2000, 300, r#"{"app":"Firefox","title":"t"}"#)])
            .await
            .unwrap();
        assert_eq!((ins, mer, dis), (1, 0, false));

        // Buckets auto-created with pinned types.
        let buckets = db.list_buckets(1).unwrap();
        assert_eq!(buckets.len(), 1);
        assert_eq!(buckets[0].0, "aw-watcher-window");
        assert_eq!(buckets[0].1, "currentwindow");

        remove_db_files(&path);
    }

    /// Audit finding 5: a late detail arrival (same ts, data = stored PLUS
    /// detail/detail_kind) must MERGE into one row — not insert a duplicate
    /// overlapping row. Exact (ts,data) merge and the insert fallback for
    /// anything else stay unchanged.
    #[tokio::test]
    async fn late_detail_arrival_merges_instead_of_duplicating() {
        let (db, path) = test_db("detail-merge");
        db.create_user("u1", "hash", "user").await.unwrap();

        // First arrival: site-only data, no detail yet.
        let (ins, mer, dis) = db
            .ingest(
                1,
                dev("d1"),
                vec![ev("aw-watcher-web", 1000, 500, r#"{"site":"YouTube","url":"https://youtube.com/watch?v=abc"}"#)],
            )
            .await
            .unwrap();
        assert_eq!((ins, mer, dis), (1, 0, false));

        // Late detail: SAME ts, data = stored PLUS detail/detail_kind → MERGE
        // into the one row (end extended to max, richer data kept) — not a duplicate.
        let (ins, mer, dis) = db
            .ingest(
                1,
                dev("d1"),
                vec![ev(
                    "aw-watcher-web",
                    1000,
                    2500,
                    r#"{"detail":"abc","detail_kind":"clip","site":"YouTube","url":"https://youtube.com/watch?v=abc"}"#,
                )],
            )
            .await
            .unwrap();
        assert_eq!((ins, mer, dis), (0, 1, false));

        let rows = db.events_in_range(1, 0, 10_000, None).unwrap();
        assert_eq!(rows.len(), 1, "late detail must merge, not insert a duplicate");
        assert_eq!(rows[0].endtime_ms, 1000 + 2500, "end extended to max(existing, incoming)");
        assert_eq!(rows[0].data["detail"].as_str(), Some("abc"));
        assert_eq!(rows[0].data["detail_kind"].as_str(), Some("clip"));

        // Exact-data retry still merges (pinned behaviour unchanged).
        let (ins, mer, dis) = db
            .ingest(
                1,
                dev("d1"),
                vec![ev(
                    "aw-watcher-web",
                    1000,
                    100,
                    r#"{"detail":"abc","detail_kind":"clip","site":"YouTube","url":"https://youtube.com/watch?v=abc"}"#,
                )],
            )
            .await
            .unwrap();
        assert_eq!((ins, mer, dis), (0, 1, false));
        assert_eq!(db.events_in_range(1, 0, 10_000, None).unwrap().len(), 1);

        // Anything that is NOT "stored + detail keys" keeps the old insert path:
        // an extra NON-detail key at the same ts → new row.
        let (ins, mer, dis) = db
            .ingest(
                1,
                dev("d1"),
                vec![ev(
                    "aw-watcher-web",
                    1000,
                    300,
                    r#"{"detail":"abc","detail_kind":"clip","note":"x","site":"YouTube","url":"https://youtube.com/watch?v=abc"}"#,
                )],
            )
            .await
            .unwrap();
        assert_eq!((ins, mer, dis), (1, 0, false));

        // A CHANGED stored field at the same ts → new row too.
        let (ins, mer, dis) = db
            .ingest(
                1,
                dev("d1"),
                vec![ev(
                    "aw-watcher-web",
                    1000,
                    300,
                    r#"{"detail":"abc","detail_kind":"clip","site":"Other","url":"https://youtube.com/watch?v=abc"}"#,
                )],
            )
            .await
            .unwrap();
        assert_eq!((ins, mer, dis), (1, 0, false));
        assert_eq!(db.events_in_range(1, 0, 10_000, None).unwrap().len(), 3);

        remove_db_files(&path);
    }

    #[tokio::test]
    async fn merge_is_scoped_per_user_and_device() {
        let (db, path) = test_db("scope-merge");
        let u1 = db.create_user("u1", "hash", "user").await.unwrap();
        let u2 = db.create_user("u2", "hash", "user").await.unwrap();
        assert_eq!((u1, u2), (1, 2));

        // User 1 inserts an event at ts=1000.
        db.ingest(1, dev("d1"), vec![ev("aw-watcher-window", 1000, 500, r#"{"app":"A"}"#)]).await.unwrap();
        // User 2 with the SAME device id and same event → must NOT merge into user 1's row.
        let (ins2, mer2, dis2) = db
            .ingest(2, dev("d1"), vec![ev("aw-watcher-window", 1000, 500, r#"{"app":"A"}"#)])
            .await
            .unwrap();
        assert_eq!((ins2, mer2, dis2), (1, 0, false));
        // User 1's own repeat still merges.
        let (ins1, mer1, dis1) = db
            .ingest(1, dev("d1"), vec![ev("aw-watcher-window", 1000, 900, r#"{"app":"A"}"#)])
            .await
            .unwrap();
        assert_eq!((ins1, mer1, dis1), (0, 1, false));

        // Same user, DIFFERENT device → separate stream, no merge.
        let (ins3, mer3, dis3) = db
            .ingest(1, dev("d2"), vec![ev("aw-watcher-window", 1000, 500, r#"{"app":"A"}"#)])
            .await
            .unwrap();
        assert_eq!((ins3, mer3, dis3), (1, 0, false));

        // Scoping isolation: each user's reads only see their own rows.
        let u1 = db.events_in_range(1, 0, 100_000, None).unwrap();
        let u2 = db.events_in_range(2, 0, 100_000, None).unwrap();
        assert_eq!(u1.len(), 2); // merged row + d2 row
        assert_eq!(u2.len(), 1);

        // Device lists are user-scoped too.
        let d1 = db.list_devices(1).unwrap();
        let d2 = db.list_devices(2).unwrap();
        assert_eq!(d1.len(), 2); // d1 + d2 (same id space, different users)
        assert_eq!(d2.len(), 1);

        remove_db_files(&path);
    }

    #[tokio::test]
    async fn batch_ingest_counts_are_exact() {
        let (db, path) = test_db("batch");
        db.create_user("u1", "hash", "user").await.unwrap();
        let events = vec![
            ev("aw-watcher-web", 100, 50, r#"{"url":"https://a.com/"}"#),
            ev("aw-watcher-web", 200, 50, r#"{"url":"https://b.com/"}"#),
            ev("aw-watcher-web", 300, 50, r#"{"url":"https://a.com/"}"#),
        ];
        let (ins, mer, dis) = db.ingest(1, dev("d1"), events).await.unwrap();
        assert_eq!((ins, mer, dis), (3, 0, false));

        // Last event ts=300 same data → merge.
        let (ins, mer, dis) = db
            .ingest(1, dev("d1"), vec![ev("aw-watcher-web", 300, 90, r#"{"url":"https://a.com/"}"#)])
            .await
            .unwrap();
        assert_eq!((ins, mer, dis), (0, 1, false));

        let all = db.events_in_range(1, 0, 10_000, None).unwrap();
        assert_eq!(all.len(), 3);
        remove_db_files(&path);
    }

    /// Range reads respect per-user scoping (replaces the deleted SQL
    /// aggregation fast paths — §20.1 S13).
    #[tokio::test]
    async fn range_reads_respect_user_scoping() {
        let (db, path) = test_db("agg-scope");
        db.create_user("u1", "hash", "user").await.unwrap();
        db.create_user("u2", "hash", "user").await.unwrap();
        db.ingest(1, dev("d1"), vec![ev("aw-watcher-window", 1000, 5000, r#"{"app":"Chrome"}"#)]).await.unwrap();
        db.ingest(2, dev("d9"), vec![ev("aw-watcher-window", 1000, 7000, r#"{"app":"Firefox"}"#)]).await.unwrap();

        let u1 = db.events_in_range(1, 0, 100_000, None).unwrap();
        assert_eq!(u1.len(), 1);
        assert_eq!(u1[0].data["app"].as_str(), Some("Chrome"));
        let u2 = db.events_in_range(2, 0, 100_000, None).unwrap();
        assert_eq!(u2.len(), 1);
        assert_eq!(u2[0].data["app"].as_str(), Some("Firefox"));

        remove_db_files(&path);
    }

    #[tokio::test]
    async fn purge_and_user_delete_cascade() {
        let (db, path) = test_db("purge");
        let alice = db.create_user("alice", "hash", "user").await.unwrap();
        let bob_id = db.create_user("bob", "hash", "user").await.unwrap();
        assert_eq!((alice, bob_id), (1, 2));

        db.ingest(alice, dev("d1"), vec![ev("aw-watcher-window", 1000, 500, r#"{"app":"A"}"#)]).await.unwrap();
        db.ingest(bob_id, dev("d1"), vec![ev("aw-watcher-window", 1000, 500, r#"{"app":"B"}"#)]).await.unwrap();

        let purged = db.purge_user(1, 2000).await.unwrap();
        assert_eq!(purged, 1);
        assert!(db.events_in_range(1, 0, 100_000, None).unwrap().is_empty());
        // Other user untouched.
        assert_eq!(db.events_in_range(bob_id, 0, 100_000, None).unwrap().len(), 1);

        let existed = db.delete_user(bob_id).await.unwrap();
        assert!(existed);
        assert!(db.events_in_range(bob_id, 0, 100_000, None).unwrap().is_empty());
        assert!(db.user_by_username("bob").unwrap().is_none());

        remove_db_files(&path);
    }

    #[tokio::test]
    async fn settings_roundtrip_and_pause_expiry() {
        let (db, path) = test_db("settings");
        db.create_user("alice", "hash", "user").await.unwrap();
        let alice = 1;

        let s = db.get_settings(alice).unwrap();
        assert_eq!(s.retention_days, DEFAULT_RETENTION_DAYS);
        assert!(!s.is_paused_at(timeutil::now_ms()));

        db.upsert_settings(alice, vec![("paused".into(), "true".into()), ("pause_until_ms".into(), "9999999999999".into())], None)
            .await
            .unwrap();
        let s = db.get_settings(alice).unwrap();
        assert!(s.is_paused_at(timeutil::now_ms()));

        // Expiry-aware: a past until_ms un-pauses automatically.
        db.upsert_settings(alice, vec![("pause_until_ms".into(), "1".into())], None).await.unwrap();
        let s = db.get_settings(alice).unwrap();
        assert!(!s.is_paused_at(timeutil::now_ms()));

        // Indefinite pause (until = 0) stays paused.
        db.upsert_settings(alice, vec![("pause_until_ms".into(), "0".into())], None).await.unwrap();
        let s = db.get_settings(alice).unwrap();
        assert!(s.is_paused_at(timeutil::now_ms()));

        // Retention lives on the users row.
        db.upsert_settings(alice, vec![], Some(30)).await.unwrap();
        assert_eq!(db.get_settings(alice).unwrap().retention_days, 30);

        remove_db_files(&path);
    }

    #[tokio::test]
    async fn disabled_device_ingest_is_ignored_and_row_kept() {
        let (db, path) = test_db("device-toggle");
        db.create_user("u1", "hash", "user").await.unwrap();

        // Enabled device ingests normally.
        let (ins, mer, dis) = db
            .ingest(1, dev("d1"), vec![ev("aw-watcher-window", 1000, 500, r#"{"app":"Chrome"}"#)])
            .await
            .unwrap();
        assert_eq!((ins, mer, dis), (1, 0, false));

        // Disable it.
        assert!(db.set_device_enabled(1, "d1", false).await.unwrap());
        let devs = db.list_devices(1).unwrap();
        assert_eq!(devs.len(), 1);
        assert!(!devs[0].enabled);

        // Re-ingest → IGNORED: nothing inserted, nothing merged, flag set.
        let (ins, mer, dis) = db
            .ingest(1, dev("d1"), vec![ev("aw-watcher-window", 2000, 700, r#"{"app":"Chrome"}"#)])
            .await
            .unwrap();
        assert_eq!((ins, mer, dis), (0, 0, true));

        // Device row kept and NOT extended by the ignored batch.
        let devs = db.list_devices(1).unwrap();
        assert_eq!(devs.len(), 1);
        assert!(!devs[0].enabled);

        // No new event rows: raw (unfiltered) analytics reads hide the disabled
        // device's existing rows too (sum via events_in_range stays empty).
        assert!(db.events_in_range(1, 0, 100_000, None).unwrap().is_empty());

        // Re-enable → rows visible again + ingest works.
        assert!(db.set_device_enabled(1, "d1", true).await.unwrap());
        assert_eq!(db.events_in_range(1, 0, 100_000, None).unwrap().len(), 1);
        let (ins, mer, dis) = db
            .ingest(1, dev("d1"), vec![ev("aw-watcher-window", 3000, 100, r#"{"app":"Firefox"}"#)])
            .await
            .unwrap();
        assert_eq!((ins, mer, dis), (1, 0, false));

        // Unknown device → existed=false (404 upstream).
        assert!(!db.set_device_enabled(1, "nope", false).await.unwrap());

        remove_db_files(&path);
    }

    #[tokio::test]
    async fn ingest_stores_device_timezone_and_resolves_offsets() {
        let (db, path) = test_db("device-tz");
        db.create_user("u1", "hash", "user").await.unwrap();

        // First batch ships the device's local clock (IST = UTC+05:30).
        db.ingest(1, dev_tz("d-ist", 330, "India Standard Time"), vec![ev("aw-watcher-window", 1000, 500, r#"{"app":"A"}"#)])
            .await
            .unwrap();

        let devs = db.list_devices(1).unwrap();
        assert_eq!(devs.len(), 1);
        assert_eq!(devs[0].tz_offset_min, Some(330));
        assert_eq!(devs[0].tz_name.as_deref(), Some("India Standard Time"));

        // A batch WITHOUT tz (older agent) keeps the previously-known values.
        db.ingest(1, dev("d-ist"), vec![ev("aw-watcher-window", 2000, 500, r#"{"app":"A"}"#)]).await.unwrap();
        let devs = db.list_devices(1).unwrap();
        assert_eq!(devs[0].tz_offset_min, Some(330));
        assert_eq!(devs[0].tz_name.as_deref(), Some("India Standard Time"));

        // A batch WITH a changed tz updates the row.
        db.ingest(1, dev_tz("d-ist", -330, "America/New_York"), vec![ev("aw-watcher-window", 3000, 500, r#"{"app":"A"}"#)])
            .await
            .unwrap();
        let devs = db.list_devices(1).unwrap();
        assert_eq!(devs[0].tz_offset_min, Some(-330));
        assert_eq!(devs[0].tz_name.as_deref(), Some("America/New_York"));

        // --- resolve_offset_ms -------------------------------------------------
        let s = db.get_settings(1).unwrap();

        // Device filter → that device's tz.
        assert_eq!(db.resolve_offset_ms(1, Some("d-ist"), &s), -330 * 60_000);
        // Unknown device → server-local fallback.
        assert_eq!(db.resolve_offset_ms(1, Some("nope"), &s), timeutil::local_offset_ms());

        // Merged: no setting yet, exactly one device has data → that device's tz.
        assert_eq!(db.resolve_offset_ms(1, None, &s), -330 * 60_000);

        // User setting wins over the single-device fallback.
        db.upsert_settings(1, vec![("timezone_offset_min".into(), "60".into())], None).await.unwrap();
        let s = db.get_settings(1).unwrap();
        assert_eq!(s.tz_offset_min, Some(60));
        assert_eq!(db.resolve_offset_ms(1, None, &s), 60 * 60_000);
        // …but the device filter still follows the device's own clock.
        assert_eq!(db.resolve_offset_ms(1, Some("d-ist"), &s), -330 * 60_000);

        // Clearing the setting (empty value) → back to single-device fallback.
        db.upsert_settings(1, vec![("timezone_offset_min".into(), String::new())], None).await.unwrap();
        let s = db.get_settings(1).unwrap();
        assert_eq!(s.tz_offset_min, None);
        assert_eq!(db.resolve_offset_ms(1, None, &s), -330 * 60_000);

        remove_db_files(&path);
    }

    #[tokio::test]
    async fn migration_adds_enabled_column_to_legacy_devices_table() {
        let path = std::env::temp_dir().join(format!(
            "activity-timer-server-test-migration-{}-{}.db",
            std::process::id(),
            COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        remove_db_files(&path);

        // Simulate a pre-toggle DB: devices table WITHOUT the enabled column.
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE devices ( \
                    user_id INTEGER NOT NULL, \
                    id TEXT NOT NULL, \
                    hostname TEXT, \
                    os TEXT, \
                    last_seen_ms INTEGER NOT NULL, \
                    created_ms INTEGER NOT NULL, \
                    PRIMARY KEY (user_id, id) \
                );",
            )
            .unwrap();
        }

        // Db::open runs the migration (ALTER TABLE ... ADD COLUMN enabled).
        let db = Db::open(&path).expect("open legacy db");
        db.create_user("u1", "hash", "user").await.unwrap();

        // Legacy device registers as enabled by default and ingests normally.
        let (ins, mer, dis) = db
            .ingest(1, dev("legacy-dev"), vec![ev("aw-watcher-window", 1000, 500, r#"{"app":"Chrome"}"#)])
            .await
            .unwrap();
        assert_eq!((ins, mer, dis), (1, 0, false));
        let devs = db.list_devices(1).unwrap();
        assert_eq!(devs.len(), 1);
        assert!(devs[0].enabled);
        // The tz columns were added by the same migration and accept values.
        assert_eq!(devs[0].tz_offset_min, None);
        db.ingest(1, dev_tz("legacy-dev", 330, "India Standard Time"), vec![ev("aw-watcher-window", 2500, 500, r#"{"app":"Chrome"}"#)])
            .await
            .unwrap();
        let devs = db.list_devices(1).unwrap();
        assert_eq!(devs[0].tz_offset_min, Some(330));
        assert_eq!(devs[0].tz_name.as_deref(), Some("India Standard Time"));

        // The toggle works on the migrated table.
        assert!(db.set_device_enabled(1, "legacy-dev", false).await.unwrap());
        let (ins, mer, dis) = db
            .ingest(1, dev("legacy-dev"), vec![ev("aw-watcher-window", 2000, 500, r#"{"app":"Chrome"}"#)])
            .await
            .unwrap();
        assert_eq!((ins, mer, dis), (0, 0, true));

        remove_db_files(&path);
    }

    #[tokio::test]
    async fn default_presets_seed_only_when_user_has_no_rules() {
        let (db, path) = test_db("presets");

        // Fresh DB → a new user gets the 5 default presets at creation.
        db.create_user("u1", "hash", "user").await.unwrap();
        let cats = db.list_categories(1).unwrap();
        assert_eq!(cats.len(), 5);
        let mut names: Vec<&str> = cats.iter().map(|c| c.name.as_str()).collect();
        names.sort();
        assert_eq!(names, vec!["Communication", "Dev", "Media", "Social", "Work"]);
        // Distinct vivid colors.
        let mut colors: Vec<&str> = cats.iter().map(|c| c.color.as_str()).collect();
        colors.sort();
        colors.dedup();
        assert_eq!(colors.len(), 5);

        // Explicit re-seed is a no-op while rules exist.
        assert_eq!(db.seed_default_categories(1).await.unwrap(), 0);
        assert_eq!(db.list_categories(1).unwrap().len(), 5);

        // User edits the rule set → seeding never overwrites.
        db.replace_categories(
            1,
            vec![CategoryInsert {
                name: "Custom".into(),
                color: "#22d3ee".into(),
                priority: 0,
                match_field: MatchField::Domain,
                match_type: MatchType::Contains,
                pattern: "example.com".into(),
                productivity: None,
            }],
        )
        .await
        .unwrap();
        assert_eq!(db.seed_default_categories(1).await.unwrap(), 0);
        let cats = db.list_categories(1).unwrap();
        assert_eq!(cats.len(), 1);
        assert_eq!(cats[0].name, "Custom");

        // Even an intentionally EMPTIED rule set is respected (seed marker).
        db.replace_categories(1, vec![]).await.unwrap();
        assert_eq!(db.seed_default_categories(1).await.unwrap(), 0);
        assert!(db.list_categories(1).unwrap().is_empty());

        // A second fresh user still gets the presets.
        db.create_user("u2", "hash", "user").await.unwrap();
        assert_eq!(db.list_categories(2).unwrap().len(), 5);

        remove_db_files(&path);
    }

    /// §20.1 S4: merge by EXACT (user, device, bucket, starttime_ms) equality —
    /// out-of-order batches and same-ts different-data streams merge into their
    /// OWN row instead of duplicating it (the old "stream last row" lookup
    /// missed both cases).
    #[tokio::test]
    async fn merge_by_exact_starttime_handles_out_of_order_and_same_ts_streams() {
        let (db, path) = test_db("merge-eq");
        db.create_user("u1", "hash", "user").await.unwrap();

        // Out-of-order: ts=2000 lands FIRST; a repeat of ts=1000 must merge into
        // the ts=1000 row — the last-row lookup would insert a duplicate.
        db.ingest(1, dev("d1"), vec![ev("aw-watcher-window", 2000, 500, r#"{"app":"B"}"#)]).await.unwrap();
        db.ingest(1, dev("d1"), vec![ev("aw-watcher-window", 1000, 500, r#"{"app":"A"}"#)]).await.unwrap();
        let (ins, mer, _) = db
            .ingest(1, dev("d1"), vec![ev("aw-watcher-window", 1000, 900, r#"{"app":"A"}"#)])
            .await
            .unwrap();
        assert_eq!((ins, mer), (0, 1), "repeat of an EARLIER ts merges, not duplicates");
        let rows = db.events_in_range(1, 0, 10_000, None).unwrap();
        assert_eq!(rows.len(), 2);
        let a = rows.iter().find(|r| r.data["app"].as_str() == Some("A")).unwrap();
        assert_eq!(a.endtime_ms, 1900, "extended to max(existing, incoming)");

        // Same-ts DIFFERENT-data stream: each app's heartbeat merges into ITS
        // own row (two rows share starttime_ms=1000 on d2).
        db.ingest(
            1,
            dev("d2"),
            vec![
                ev("aw-watcher-window", 1000, 100, r#"{"app":"A"}"#),
                ev("aw-watcher-window", 1000, 100, r#"{"app":"B"}"#),
            ],
        )
        .await
        .unwrap();
        let (ins, mer, _) = db
            .ingest(1, dev("d2"), vec![ev("aw-watcher-window", 1000, 400, r#"{"app":"A"}"#)])
            .await
            .unwrap();
        assert_eq!((ins, mer), (0, 1), "same-ts heartbeat merges into the matching-data row");
        let d2 = db.events_in_range(1, 0, 10_000, Some("d2")).unwrap();
        assert_eq!(d2.len(), 2, "no duplicate row");
        let a2 = d2.iter().find(|r| r.data["app"].as_str() == Some("A")).unwrap();
        assert_eq!(a2.endtime_ms, 1400);

        remove_db_files(&path);
    }

    /// CONCURRENT MULTI-TAB web events: the extension emits web events for
    /// multiple concurrently-active tabs (focused + audible/playing), each with
    /// its own open/close segment and url/title/detail. Rows of different tabs
    /// at the SAME starttime stay separate (exact-ts merge only collapses
    /// same-data or same-tab late-detail rows); each tab's heartbeat merges
    /// into ITS OWN row; a late-detail arrival merges per tab. No cross-tab
    /// collapse anywhere.
    #[tokio::test]
    async fn concurrent_tab_rows_stay_separate_and_merge_per_tab() {
        let (db, path) = test_db("concurrent-tabs");
        db.create_user("u1", "hash", "user").await.unwrap();

        const TAB_A: &str = r#"{"browser":"Librewolf","domain":"twitter.com","site":"X","title":"Home","url":"https://twitter.com/home"}"#;
        const TAB_B: &str = r#"{"browser":"Librewolf","domain":"youtube.com","site":"YouTube","title":"vid","url":"https://www.youtube.com/watch?v=x"}"#;
        const TAB_B_RICH: &str = r#"{"browser":"Librewolf","detail":"LTT","detail_kind":"channel","domain":"youtube.com","site":"YouTube","title":"vid","url":"https://www.youtube.com/watch?v=x"}"#;

        // Both tabs open at the SAME ts → two separate rows.
        let (ins, mer, _) = db
            .ingest(
                1,
                dev("d1"),
                vec![
                    ev("aw-watcher-web", 1_000, 500, TAB_A),
                    ev("aw-watcher-web", 1_000, 500, TAB_B),
                ],
            )
            .await
            .unwrap();
        assert_eq!((ins, mer), (2, 0), "two concurrent tabs = two rows");

        // Tab A heartbeat (same ts, same data, longer duration) → merges into
        // A's OWN row even though tab B's row shares the timestamp.
        let (ins, mer, _) = db
            .ingest(1, dev("d1"), vec![ev("aw-watcher-web", 1_000, 2_500, TAB_A)])
            .await
            .unwrap();
        assert_eq!((ins, mer), (0, 1));

        // Tab B late-detail arrival (same ts, B data + detail keys) → merges
        // into B's row only (richer data wins), never into tab A's.
        let (ins, mer, _) = db
            .ingest(1, dev("d1"), vec![ev("aw-watcher-web", 1_000, 3_000, TAB_B_RICH)])
            .await
            .unwrap();
        assert_eq!((ins, mer), (0, 1));

        let rows = db.events_in_range(1, 0, 10_000, None).unwrap();
        assert_eq!(rows.len(), 2, "no cross-tab collapse");
        let a = rows.iter().find(|r| r.data["url"].as_str() == Some("https://twitter.com/home")).unwrap();
        assert_eq!(a.endtime_ms, 3_500, "tab A end extended to max(1500, 3500)");
        assert!(a.data.get("detail").is_none(), "tab A row keeps its own data");
        let b = rows.iter().find(|r| r.data.get("detail").and_then(Value::as_str) == Some("LTT")).unwrap();
        assert_eq!(b.endtime_ms, 4_000, "tab B end extended to max(1500, 4000)");
        assert_eq!(b.data["detail_kind"].as_str(), Some("channel"));

        remove_db_files(&path);
    }

    /// §20.1 S11: `browser` (and future enrichment keys) count as detail-like —
    /// a late browser arrival (stored WITHOUT browser, incoming WITH it) merges
    /// instead of inserting a duplicate.
    #[test]
    fn browser_arrival_counts_as_detail_like_extra() {
        assert!(data_plus_detail(
            r#"{"site":"YouTube","url":"https://youtube.com/"}"#,
            r#"{"browser":"Librewolf","site":"YouTube","url":"https://youtube.com/"}"#
        ));
        // A changed stored field still rejects.
        assert!(!data_plus_detail(
            r#"{"site":"YouTube"}"#,
            r#"{"browser":"Librewolf","site":"Other"}"#
        ));
        // A non-enrichment extra key still rejects (insert path).
        assert!(!data_plus_detail(
            r#"{"site":"YouTube"}"#,
            r#"{"note":"x","site":"YouTube"}"#
        ));
    }

    #[tokio::test]
    async fn late_browser_arrival_merges_into_one_row() {
        let (db, path) = test_db("browser-late");
        db.create_user("u1", "hash", "user").await.unwrap();

        // First arrival WITHOUT browser (older agent / pre-browser extension).
        let (ins, mer, _) = db
            .ingest(
                1,
                dev("d1"),
                vec![ev("aw-watcher-web", 1000, 500, r#"{"site":"YouTube","url":"https://youtube.com/"}"#)],
            )
            .await
            .unwrap();
        assert_eq!((ins, mer), (1, 0));

        // Late browser field at the SAME ts → merge, not duplicate.
        let (ins, mer, _) = db
            .ingest(
                1,
                dev("d1"),
                vec![ev(
                    "aw-watcher-web",
                    1000,
                    900,
                    r#"{"browser":"Librewolf","site":"YouTube","url":"https://youtube.com/"}"#,
                )],
            )
            .await
            .unwrap();
        assert_eq!((ins, mer), (0, 1));

        let rows = db.events_in_range(1, 0, 10_000, None).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].endtime_ms, 1900);
        assert_eq!(rows[0].data["browser"].as_str(), Some("Librewolf"));

        remove_db_files(&path);
    }

    /// §20.1 S11: `title` counts as detail-like — a late title arrival (stored
    /// WITHOUT title, incoming WITH it) merges instead of inserting a duplicate.
    /// A changed stored field still rejects; a non-enrichment extra still rejects.
    #[test]
    fn title_arrival_counts_as_detail_like_extra() {
        assert!(data_plus_detail(
            r#"{"site":"YouTube","url":"https://youtube.com/watch?v=x"}"#,
            r#"{"site":"YouTube","title":"vid","url":"https://youtube.com/watch?v=x"}"#
        ));
        // A changed stored field still rejects.
        assert!(!data_plus_detail(
            r#"{"site":"YouTube","title":"old"}"#,
            r#"{"site":"YouTube","title":"new"}"#
        ));
        // A non-enrichment extra key still rejects (insert path).
        assert!(!data_plus_detail(
            r#"{"site":"YouTube"}"#,
            r#"{"note":"x","site":"YouTube"}"#
        ));
    }

    /// Media events heartbeat-merge like web events: same ts + identical data
    /// extends the session (endtime = max), and the aw-watcher-media bucket is
    /// auto-created with its pinned type. A late title/detail arrival merges
    /// into the SAME session row (richer data adopted), never duplicating it.
    #[tokio::test]
    async fn media_heartbeat_merge_and_late_metadata() {
        let (db, path) = test_db("media-merge");
        db.create_user("u1", "hash", "user").await.unwrap();

        const M1: &str = r#"{"platform":"youtube","media_type":"video","url":"https://www.youtube.com/watch?v=x"}"#;
        const M1_RICH: &str = r#"{"platform":"youtube","media_type":"video","title":"vid","detail":"Chan","detail_kind":"channel","url":"https://www.youtube.com/watch?v=x"}"#;

        // First media heartbeat: inserted.
        let (ins, mer, dis) = db.ingest(1, dev("d1"), vec![ev("aw-watcher-media", 1000, 500, M1)]).await.unwrap();
        assert_eq!((ins, mer, dis), (1, 0, false));

        // Same ts + identical data, longer duration → merged, endtime extended.
        let (ins, mer, dis) = db.ingest(1, dev("d1"), vec![ev("aw-watcher-media", 1000, 2500, M1)]).await.unwrap();
        assert_eq!((ins, mer, dis), (0, 1, false));

        // Late title/detail arrival (same ts, stored + detail-like keys) → MERGE
        // into the one session row (richer data adopted), not a duplicate.
        let (ins, mer, dis) = db.ingest(1, dev("d1"), vec![ev("aw-watcher-media", 1000, 3000, M1_RICH)]).await.unwrap();
        assert_eq!((ins, mer, dis), (0, 1, false));

        let rows = db.events_in_range(1, 0, 10_000, None).unwrap();
        assert_eq!(rows.len(), 1, "late media metadata must merge, not duplicate");
        assert_eq!(rows[0].endtime_ms, 4000, "end extended to max(3500, 4000)");
        assert_eq!(rows[0].data["title"].as_str(), Some("vid"));
        assert_eq!(rows[0].data["detail"].as_str(), Some("Chan"));

        // Bucket auto-created with the pinned media type.
        let buckets = db.list_buckets(1).unwrap();
        assert_eq!(buckets.len(), 1);
        assert_eq!(buckets[0].0, "aw-watcher-media");
        assert_eq!(buckets[0].1, "media.session");

        remove_db_files(&path);
    }

    /// §20.1 S1 support: zero-duration (open-segment) rows are KEPT by the range
    /// read so analytics can extend them at query time (instead of dropping).
    #[tokio::test]
    async fn open_dur0_rows_are_returned_by_range_reads() {
        let (db, path) = test_db("open-seg");
        db.create_user("u1", "hash", "user").await.unwrap();
        db.ingest(1, dev("d1"), vec![ev("aw-watcher-window", 1000, 0, r#"{"app":"Chrome"}"#)]).await.unwrap();

        let rows = db.events_in_range(1, 0, 10_000, None).unwrap();
        assert_eq!(rows.len(), 1, "dur-0 open segment must not be dropped");
        assert_eq!(rows[0].starttime_ms, 1000);
        assert_eq!(rows[0].endtime_ms, 1000);

        remove_db_files(&path);
    }

    /// §20.1 S6: bounded range reads report exact truncation (limit+1 fetch).
    #[tokio::test]
    async fn range_reads_limited_bounds_and_reports_truncation() {
        let (db, path) = test_db("range-limit");
        db.create_user("u1", "hash", "user").await.unwrap();
        for ts in [1000, 2000, 3000] {
            db.ingest(1, dev("d1"), vec![ev("aw-watcher-window", ts, 100, r#"{"app":"A"}"#)]).await.unwrap();
        }

        let (rows, truncated) = db.events_in_range_limited(1, 0, 10_000, None, 2).unwrap();
        assert!(truncated);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].starttime_ms, 1000, "earliest rows kept");

        let (rows2, truncated2) = db.events_in_range_limited(1, 0, 10_000, None, 3).unwrap();
        assert!(!truncated2);
        assert_eq!(rows2.len(), 3);

        remove_db_files(&path);
    }

    /// §20.1 S7: the reader pool serves concurrent reads (WAL) without
    /// deadlocking — more concurrent readers than pool slots still complete.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn reader_pool_serves_concurrent_reads() {
        let (db, path) = test_db("pool");
        db.create_user("u1", "hash", "user").await.unwrap();
        db.ingest(1, dev("d1"), vec![ev("aw-watcher-window", 1000, 500, r#"{"app":"A"}"#)]).await.unwrap();

        let mut handles = Vec::new();
        for _ in 0..16 {
            let db = db.clone();
            handles.push(tokio::spawn(async move {
                db.events_in_range(1, 0, 10_000, None).unwrap().len()
            }));
        }
        for h in handles {
            assert_eq!(h.await.unwrap(), 1);
        }

        remove_db_files(&path);
    }

    /// §20.1 S8: table-driven column migrations — a legacy DB whose categories
    /// table predates `productivity` gets the column added on open.
    #[tokio::test]
    async fn migration_adds_productivity_column_to_legacy_categories() {
        let path = std::env::temp_dir().join(format!(
            "activity-timer-server-test-migration-cat-{}-{}.db",
            std::process::id(),
            COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        remove_db_files(&path);

        // Simulate a pre-productivity DB: categories table WITHOUT the column.
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE categories ( \
                    id INTEGER PRIMARY KEY AUTOINCREMENT, \
                    user_id INTEGER NOT NULL, \
                    name TEXT NOT NULL, \
                    color TEXT NOT NULL DEFAULT '#8b5cf6', \
                    priority INTEGER NOT NULL DEFAULT 0, \
                    match_field TEXT NOT NULL, \
                    match_type TEXT NOT NULL, \
                    pattern TEXT NOT NULL \
                );",
            )
            .unwrap();
        }

        let db = Db::open(&path).expect("open legacy db");
        db.create_user("u1", "hash", "user").await.unwrap();

        // A rule WITH productivity round-trips through the migrated column.
        db.replace_categories(
            1,
            vec![CategoryInsert {
                name: "Focus".into(),
                color: "#4ade80".into(),
                priority: 1,
                match_field: MatchField::Domain,
                match_type: MatchType::Contains,
                pattern: "github".into(),
                productivity: Some("focus".into()),
            }],
        )
        .await
        .unwrap();
        let cats = db.list_categories(1).unwrap();
        assert_eq!(cats.len(), 1);
        assert_eq!(cats[0].productivity.as_deref(), Some("focus"));

        remove_db_files(&path);
    }

    /// §20.1 S16: expired sessions are purged (retention-loop hygiene) while
    /// live sessions survive. (Note: `create_session` also purges expired rows
    /// first — so the expired row is inserted AFTER the live one to survive
    /// until the explicit purge.)
    #[tokio::test]
    async fn purge_expired_sessions_removes_only_old_tokens() {
        let (db, path) = test_db("sess-purge");
        db.create_user("u1", "hash", "user").await.unwrap();

        let now = timeutil::now_ms();
        db.create_session("live-hash", 1, now, now + 100_000).await.unwrap();
        db.create_session("expired-hash", 1, now - 10_000, now - 5_000).await.unwrap();

        let purged = db.purge_expired_sessions().await.unwrap();
        assert_eq!(purged, 1);
        assert!(db.resolve_session("expired-hash").unwrap().is_none());
        assert!(db.resolve_session("live-hash").unwrap().is_some());

        remove_db_files(&path);
    }

    /// §20.1 S3: setting a user's password invalidates that user's sessions.
    #[tokio::test]
    async fn password_reset_invalidates_sessions() {
        let (db, path) = test_db("pw-reset");
        db.create_user("u1", "hash", "user").await.unwrap();
        let now = timeutil::now_ms();
        db.create_session("tok-hash", 1, now, now + 100_000).await.unwrap();
        assert!(db.resolve_session("tok-hash").unwrap().is_some());

        assert!(db.set_user_password(1, "new-hash").await.unwrap());
        assert!(db.resolve_session("tok-hash").unwrap().is_none(), "old session must be dead");

        remove_db_files(&path);
    }
}