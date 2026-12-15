//! SQLite storage: WAL mode, batched writes on a dedicated writer thread,
//! separate reader connection so queries never block ingests.
//!
//! Write path mirrors ActivityWatch's worker-thread design: all mutations go
//! through a `std::sync::mpsc` channel to one std::thread that owns the write
//! connection. Incoming ops are buffered and flushed in ONE transaction every
//! ~5 s or when the buffer reaches 100 rows, whichever comes first.
//!
//! Heartbeat merge (pinned in plan §3.3): on ingest, if the bucket's last event
//! has the same `timestamp_ms` AND the exact same `data` JSON string → extend
//! it (`duration_ms = max(existing, incoming)`) and count as merged; otherwise
//! insert a new row.

use std::fs;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use tokio::sync::oneshot;

use crate::config::{Config, KEY_IDLE_THRESHOLD_SECS, KEY_PAUSED, KEY_RETENTION_DAYS};

/// Flush cadence for the write buffer.
const FLUSH_INTERVAL: Duration = Duration::from_secs(5);
/// Flush as soon as this many rows are buffered.
const FLUSH_ROW_LIMIT: usize = 100;

/// A raw event as accepted from watchers / extensions (before enrichment).
#[derive(Debug, Clone)]
pub struct RawEvent {
    pub timestamp_ms: i64,
    pub duration_ms: i64,
    /// Serialized JSON object — stored verbatim; merge compares this string.
    pub data: String,
}

/// An event as read back from the DB (data parsed).
#[derive(Debug, Clone, serde::Serialize)]
pub struct EventRow {
    pub id: i64,
    pub bucket_id: String,
    pub timestamp_ms: i64,
    pub duration_ms: i64,
    pub data: Value,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct BucketRow {
    pub id: String,
    pub name: Option<String>,
    pub r#type: Option<String>,
}

/// Messages sent to the writer thread. Every op carries a reply channel so the
/// caller gets exact counts (or an error) once its work is committed.
enum WriteOp {
    Ingest {
        bucket_id: String,
        events: Vec<RawEvent>,
        reply: oneshot::Sender<Result<(usize, usize), String>>,
    },
    DeleteEvents {
        bucket_id: String,
        start_ms: i64,
        end_ms: i64,
        reply: oneshot::Sender<Result<usize, String>>,
    },
    Purge {
        before_ms: i64,
        reply: oneshot::Sender<Result<usize, String>>,
    },
    SetConfigValue {
        key: String,
        value: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
}

/// Prepared statements owned by the writer thread (prepared once, reused).
struct WriteStmts<'c> {
    bucket_insert: rusqlite::Statement<'c>,
    event_insert: rusqlite::Statement<'c>,
    last_event: rusqlite::Statement<'c>,
    event_extend: rusqlite::Statement<'c>,
    delete_events: rusqlite::Statement<'c>,
    purge_events: rusqlite::Statement<'c>,
    config_upsert: rusqlite::Statement<'c>,
}

/// Handle shared across the app: reader connection + writer channel.
#[derive(Clone)]
pub struct Db {
    reader: Arc<Mutex<Connection>>,
    writer_tx: Sender<WriteOp>,
}

impl Db {
    /// Open (or create) the DB at `path`, run pragmas + schema, and spawn the
    /// writer thread. The returned tuple keeps the join handle so callers can
    /// shut the writer down cleanly on exit.
    pub fn open(path: &Path) -> Result<(Db, std::thread::JoinHandle<()>), String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| format!("create data dir: {e}"))?;
            }
        }

        // Reader connection (queries only).
        let reader = Connection::open(path).map_err(|e| e.to_string())?;
        apply_pragmas(&reader).map_err(|e| e.to_string())?;
        init_schema(&reader).map_err(|e| e.to_string())?;

        // Writer connection on its own thread.
        let writer_path = path.to_path_buf();
        let (tx, rx) = mpsc::channel::<WriteOp>();
        let handle = std::thread::Builder::new()
            .name("db-writer".into())
            .spawn(move || match open_writer(&writer_path) {
                Ok(conn) => writer_loop(conn, rx),
                Err(e) => eprintln!("[db] writer thread failed to open DB: {e}"),
            })
            .map_err(|e| format!("spawn writer thread: {e}"))?;

        Ok((Db { reader: Arc::new(Mutex::new(reader)), writer_tx: tx }, handle))
    }

    // ------------------------------------------------------------------
    // Write path (through the writer thread)
    // ------------------------------------------------------------------

    /// Ingest a batch of events into `bucket_id` (auto-creates the bucket).
    /// Returns (inserted, merged). Awaits the flush, so counts are exact.
    pub async fn ingest(&self, bucket_id: &str, events: Vec<RawEvent>) -> Result<(usize, usize), String> {
        if events.is_empty() {
            return Ok((0, 0));
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        self.writer_tx
            .send(WriteOp::Ingest {
                bucket_id: bucket_id.to_string(),
                events,
                reply: reply_tx,
            })
            .map_err(|_| "writer thread is gone".to_string())?;
        reply_rx.await.map_err(|_| "writer thread dropped the reply".to_string())?
    }

    /// Fire-and-forget ingest for watchers: ordering is preserved by the
    /// single writer channel; no reply is awaited (counts aren't needed).
    pub fn ingest_fire_forget(&self, bucket_id: &str, event: RawEvent) -> bool {
        let (reply_tx, reply_rx) = oneshot::channel();
        drop(reply_rx); // nobody will read the reply
        self.writer_tx
            .send(WriteOp::Ingest {
                bucket_id: bucket_id.to_string(),
                events: vec![event],
                reply: reply_tx,
            })
            .is_ok()
    }

    /// Delete events overlapping [start_ms, end_ms] in a bucket.
    pub async fn delete_events(&self, bucket_id: &str, start_ms: i64, end_ms: i64) -> Result<usize, String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.writer_tx
            .send(WriteOp::DeleteEvents {
                bucket_id: bucket_id.to_string(),
                start_ms,
                end_ms,
                reply: reply_tx,
            })
            .map_err(|_| "writer thread is gone".to_string())?;
        reply_rx.await.map_err(|_| "writer thread dropped the reply".to_string())?
    }

    /// Delete all events starting before `before_ms` (retention purge).
    pub async fn purge(&self, before_ms: i64) -> Result<usize, String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.writer_tx
            .send(WriteOp::Purge { before_ms, reply: reply_tx })
            .map_err(|_| "writer thread is gone".to_string())?;
        reply_rx.await.map_err(|_| "writer thread dropped the reply".to_string())?
    }

    /// Persist one config key.
    pub async fn set_config_value(&self, key: &str, value: &str) -> Result<(), String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.writer_tx
            .send(WriteOp::SetConfigValue {
                key: key.to_string(),
                value: value.to_string(),
                reply: reply_tx,
            })
            .map_err(|_| "writer thread is gone".to_string())?;
        reply_rx.await.map_err(|_| "writer thread dropped the reply".to_string())?
    }

    // ------------------------------------------------------------------
    // Read path (separate connection — never blocks writes)
    // ------------------------------------------------------------------

    fn with_reader<F, T>(&self, f: F) -> Result<T, String>
    where
        F: FnOnce(&Connection) -> rusqlite::Result<T>,
    {
        let conn = self.reader.lock().map_err(|_| "reader connection poisoned".to_string())?;
        f(&conn).map_err(|e| e.to_string())
    }

    pub fn list_buckets(&self) -> Result<Vec<BucketRow>, String> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare("SELECT id, name, type FROM buckets ORDER BY id")?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(BucketRow {
                        id: r.get::<_, String>(0)?,
                        name: r.get::<_, Option<String>>(1)?,
                        r#type: r.get::<_, Option<String>>(2)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// Events in `bucket_id` overlapping [start_ms, end_ms], clipped to the
    /// range, oldest first.
    pub fn get_events(&self, bucket_id: &str, start_ms: i64, end_ms: i64, limit: i64) -> Result<Vec<EventRow>, String> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, bucket_id, timestamp_ms, duration_ms, data FROM events \
                 WHERE bucket_id = ?1 AND timestamp_ms <= ?2 AND timestamp_ms + duration_ms >= ?3 \
                 ORDER BY timestamp_ms ASC, id ASC LIMIT ?4",
            )?;
            let rows = stmt
                .query_map(params![bucket_id, end_ms, start_ms, limit], |r| Ok(row_to_event(r)?))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            // Clip each event to the requested range.
            Ok(rows
                .into_iter()
                .map(|mut ev| {
                    let ts = ev.timestamp_ms.max(start_ms);
                    let end = (ev.timestamp_ms + ev.duration_ms).min(end_ms);
                    ev.timestamp_ms = ts;
                    ev.duration_ms = (end - ts).max(0);
                    ev
                })
                .collect())
        })
    }

    /// Latest event of a bucket (by timestamp, then id).
    pub fn last_event(&self, bucket_id: &str) -> Result<Option<EventRow>, String> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, bucket_id, timestamp_ms, duration_ms, data FROM events \
                 WHERE bucket_id = ?1 ORDER BY timestamp_ms DESC, id DESC LIMIT 1",
            )?;
            stmt.query_row(params![bucket_id], |r| Ok(row_to_event(r)?)).optional()
        })
    }

    /// All events overlapping [start_ms, end_ms] across every bucket.
    pub fn all_events_in_range(&self, start_ms: i64, end_ms: i64) -> Result<Vec<EventRow>, String> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, bucket_id, timestamp_ms, duration_ms, data FROM events \
                 WHERE timestamp_ms <= ?1 AND timestamp_ms + duration_ms >= ?2 \
                 ORDER BY timestamp_ms ASC, id ASC",
            )?;
            let rows = stmt
                .query_map(params![end_ms, start_ms], |r| Ok(row_to_event(r)?))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// Load persisted config values (missing keys fall back to defaults).
    pub fn load_config(&self) -> Result<Config, String> {
        self.with_reader(|conn| {
            let get = |key: &str| -> rusqlite::Result<Option<String>> {
                let mut stmt = conn.prepare("SELECT value FROM key_value WHERE key = ?1")?;
                stmt.query_row(params![key], |r| r.get::<_, String>(0)).optional()
            };
            let retention_days = get(KEY_RETENTION_DAYS)?
                .and_then(|v| v.parse().ok())
                .unwrap_or(crate::config::DEFAULT_RETENTION_DAYS);
            let idle_threshold_secs = get(KEY_IDLE_THRESHOLD_SECS)?
                .and_then(|v| v.parse().ok())
                .unwrap_or(crate::config::DEFAULT_IDLE_THRESHOLD_SECS);
            let paused = get(KEY_PAUSED)?
                .as_deref()
                .and_then(crate::config::parse_bool)
                .unwrap_or(false);
            Ok(Config::new(retention_days, idle_threshold_secs, paused))
        })
    }
}

fn row_to_event(r: &rusqlite::Row) -> rusqlite::Result<EventRow> {
    let data_str: String = r.get(4)?;
    let data: Value = serde_json::from_str(&data_str).unwrap_or(Value::Null);
    Ok(EventRow {
        id: r.get(0)?,
        bucket_id: r.get(1)?,
        timestamp_ms: r.get(2)?,
        duration_ms: r.get(3)?,
        data,
    })
}

fn apply_pragmas(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL; \
         PRAGMA synchronous = NORMAL; \
         PRAGMA cache_size = -8000;", // ~8 MB page cache, modest footprint
    )?;
    Ok(())
}

fn init_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS buckets ( \
             id TEXT PRIMARY KEY, \
             name TEXT, \
             type TEXT \
         ); \
         CREATE TABLE IF NOT EXISTS events ( \
             id INTEGER PRIMARY KEY AUTOINCREMENT, \
             bucket_id TEXT NOT NULL, \
             timestamp_ms INTEGER NOT NULL, \
             duration_ms INTEGER NOT NULL, \
             data TEXT NOT NULL \
         ); \
         CREATE INDEX IF NOT EXISTS idx_events_bucket_ts ON events(bucket_id, timestamp_ms); \
         CREATE TABLE IF NOT EXISTS key_value ( \
             key TEXT PRIMARY KEY, \
             value TEXT NOT NULL \
         );",
    )?;
    Ok(())
}

fn open_writer(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    apply_pragmas(&conn)?;
    init_schema(&conn)?;
    conn.busy_timeout(Duration::from_secs(10))?;
    Ok(conn)
}

/// Default bucket name/type for auto-created buckets.
fn bucket_defaults(bucket_id: &str) -> (String, &'static str) {
    match bucket_id {
        "aw-watcher-window" => ("Window watcher".to_string(), "currentwindow"),
        "aw-watcher-afk" => ("AFK watcher".to_string(), "afkstatus"),
        "aw-watcher-web" => ("Web watcher".to_string(), "web.tab.current"),
        _ => (bucket_id.to_string(), "unknown"),
    }
}

/// Writer thread main loop: buffer ops, flush in one transaction every ~5 s or
/// at 100 buffered rows.
fn writer_loop(conn: Connection, rx: Receiver<WriteOp>) {
    let mut stmts = match prepare_writer_stmts(&conn) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[db] failed to prepare writer statements: {e}");
            return;
        }
    };

    loop {
        let mut batch: Vec<WriteOp> = Vec::new();
        let mut rows = 0usize;
        let started = Instant::now();
        let mut disconnected = false;

        // Collect ops until the row limit or the flush interval elapses.
        while rows < FLUSH_ROW_LIMIT && started.elapsed() < FLUSH_INTERVAL {
            let wait = FLUSH_INTERVAL.saturating_sub(started.elapsed());
            match rx.recv_timeout(wait) {
                Ok(op) => {
                    rows += op_row_count(&op);
                    batch.push(op);
                }
                Err(_) => {
                    // Timeout or disconnect — distinguish with a non-blocking check.
                    if matches!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected)) {
                        disconnected = true;
                    }
                    break;
                }
            }
        }

        if !batch.is_empty() {
            flush_batch(&mut stmts, &conn, batch);
            // Keep the WAL small (passive, never blocks writers).
            let _ = conn.execute("PRAGMA wal_checkpoint(PASSIVE)", []);
        }

        if disconnected {
            break;
        }
    }

    // Drain anything still queued so senders get an error instead of hanging.
    for op in rx.try_iter() {
        fail_op(op, "writer thread shutting down");
    }
}

fn flush_batch<'c>(stmts: &mut WriteStmts<'c>, conn: &Connection, batch: Vec<WriteOp>) {
    if let Err(e) = conn.execute("BEGIN IMMEDIATE", []) {
        eprintln!("[db] BEGIN failed: {e}");
        for op in batch {
            fail_op(op, &format!("transaction start failed: {e}"));
        }
        return;
    }

    let mut deferred: Vec<(DeferredReply, OpResult)> = Vec::new();
    let mut tx_failed: Option<String> = None;
    for op in batch {
        if tx_failed.is_some() {
            fail_op(op, tx_failed.as_deref().unwrap_or("transaction aborted"));
            continue;
        }
        tx_failed = run_op(stmts, op, &mut deferred);
    }

    match tx_failed {
        Some(msg) => {
            if let Err(e) = conn.execute("ROLLBACK", []) {
                eprintln!("[db] ROLLBACK failed: {e}");
            }
            for (reply, _) in deferred {
                deliver(reply, OpResult::Err(msg.clone()));
            }
        }
        None => match conn.execute("COMMIT", []) {
            Ok(_) => {
                // Replies go out only after the commit lands, so callers never
                // observe a "successful" write that isn't visible yet.
                for (reply, result) in deferred {
                    deliver(reply, result);
                }
            }
            Err(e) => {
                eprintln!("[db] COMMIT failed: {e}");
                if let Err(e2) = conn.execute("ROLLBACK", []) {
                    eprintln!("[db] ROLLBACK after failed COMMIT: {e2}");
                }
                for (reply, _) in deferred {
                    deliver(reply, OpResult::Err(format!("commit failed: {e}")));
                }
            }
        },
    }
}

/// A reply held back until the batch transaction commits (or rolls back).
enum DeferredReply {
    Ingest(oneshot::Sender<Result<(usize, usize), String>>),
    Count(oneshot::Sender<Result<usize, String>>),
    Unit(oneshot::Sender<Result<(), String>>),
}

/// Outcome of one op, delivered to its caller after commit.
enum OpResult {
    InsertedMerge { inserted: usize, merged: usize },
    Count(usize),
    Unit,
    Err(String),
}

fn deliver(reply: DeferredReply, result: OpResult) {
    match (reply, result) {
        (DeferredReply::Ingest(tx), OpResult::InsertedMerge { inserted, merged }) => {
            let _ = tx.send(Ok((inserted, merged)));
        }
        (DeferredReply::Count(tx), OpResult::Count(n)) => {
            let _ = tx.send(Ok(n));
        }
        (DeferredReply::Unit(tx), OpResult::Unit) => {
            let _ = tx.send(Ok(()));
        }
        // Errors (or any shape mismatch) → send the error on whatever channel we have.
        (tx, other) => {
            let msg = match other {
                OpResult::Err(m) => m,
                _ => "internal error: unexpected op result".to_string(),
            };
            match tx {
                DeferredReply::Ingest(t) => {
                    let _ = t.send(Err(msg));
                }
                DeferredReply::Count(t) => {
                    let _ = t.send(Err(msg));
                }
                DeferredReply::Unit(t) => {
                    let _ = t.send(Err(msg));
                }
            }
        }
    }
}

fn op_row_count(op: &WriteOp) -> usize {
    match op {
        WriteOp::Ingest { events, .. } => events.len(),
        _ => 1,
    }
}

/// Reply to an op that never got executed (pre-transaction failure or abort).
fn fail_op(op: WriteOp, msg: &str) {
    match op {
        WriteOp::Ingest { reply, .. } => {
            let _ = reply.send(Err(msg.to_string()));
        }
        WriteOp::DeleteEvents { reply, .. } => {
            let _ = reply.send(Err(msg.to_string()));
        }
        WriteOp::Purge { reply, .. } => {
            let _ = reply.send(Err(msg.to_string()));
        }
        WriteOp::SetConfigValue { reply, .. } => {
            let _ = reply.send(Err(msg.to_string()));
        }
    }
}

fn prepare_writer_stmts<'c>(conn: &'c Connection) -> rusqlite::Result<WriteStmts<'c>> {
    Ok(WriteStmts {
        bucket_insert: conn.prepare("INSERT OR IGNORE INTO buckets(id, name, type) VALUES(?1, ?2, ?3)")?,
        event_insert: conn.prepare(
            "INSERT INTO events(bucket_id, timestamp_ms, duration_ms, data) VALUES(?1, ?2, ?3, ?4)",
        )?,
        last_event: conn.prepare(
            "SELECT id, timestamp_ms, duration_ms, data FROM events \
             WHERE bucket_id = ?1 ORDER BY timestamp_ms DESC, id DESC LIMIT 1",
        )?,
        event_extend: conn.prepare("UPDATE events SET duration_ms = MAX(duration_ms, ?2) WHERE id = ?1")?,
        delete_events: conn.prepare(
            "DELETE FROM events WHERE bucket_id = ?1 AND timestamp_ms <= ?2 \
             AND timestamp_ms + duration_ms >= ?3",
        )?,
        purge_events: conn.prepare("DELETE FROM events WHERE timestamp_ms < ?1")?,
        config_upsert: conn.prepare(
            "INSERT INTO key_value(key, value) VALUES(?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )?,
    })
}

/// Run one op inside the open transaction. The reply is deferred until commit;
/// returns `Some(error)` when the batch must be rolled back.
fn run_op<'c>(
    stmts: &mut WriteStmts<'c>,
    op: WriteOp,
    out: &mut Vec<(DeferredReply, OpResult)>,
) -> Option<String> {
    match op {
        WriteOp::Ingest { bucket_id, events, reply } => match ingest_events(stmts, &bucket_id, &events) {
            Ok((inserted, merged)) => {
                out.push((DeferredReply::Ingest(reply), OpResult::InsertedMerge { inserted, merged }));
                None
            }
            Err(e) => {
                let msg = e.to_string();
                out.push((DeferredReply::Ingest(reply), OpResult::Err(msg.clone())));
                Some(msg)
            }
        },
        WriteOp::DeleteEvents { bucket_id, start_ms, end_ms, reply } => match stmts.delete_events.execute(params![bucket_id, end_ms, start_ms]) {
            Ok(n) => {
                out.push((DeferredReply::Count(reply), OpResult::Count(n)));
                None
            }
            Err(e) => {
                let msg = e.to_string();
                out.push((DeferredReply::Count(reply), OpResult::Err(msg.clone())));
                Some(msg)
            }
        },
        WriteOp::Purge { before_ms, reply } => match stmts.purge_events.execute(params![before_ms]) {
            Ok(n) => {
                out.push((DeferredReply::Count(reply), OpResult::Count(n)));
                None
            }
            Err(e) => {
                let msg = e.to_string();
                out.push((DeferredReply::Count(reply), OpResult::Err(msg.clone())));
                Some(msg)
            }
        },
        WriteOp::SetConfigValue { key, value, reply } => match stmts.config_upsert.execute(params![key, value]) {
            Ok(_) => {
                out.push((DeferredReply::Unit(reply), OpResult::Unit));
                None
            }
            Err(e) => {
                let msg = e.to_string();
                out.push((DeferredReply::Unit(reply), OpResult::Err(msg.clone())));
                Some(msg)
            }
        },
    }
}

/// Heartbeat-merge ingest: same bucket last event with identical timestamp_ms
/// and identical data JSON string → extend duration (max), count as merged;
/// otherwise insert. Returns (inserted, merged).
fn ingest_events<'c>(
    stmts: &mut WriteStmts<'c>,
    bucket_id: &str,
    events: &[RawEvent],
) -> Result<(usize, usize), rusqlite::Error> {
    let (name, btype) = bucket_defaults(bucket_id);
    stmts.bucket_insert.execute(params![bucket_id, name, btype])?;

    let mut inserted = 0usize;
    let mut merged = 0usize;

    for ev in events {
        let last: Option<(i64, i64, String)> = stmts
            .last_event
            .query_row(params![bucket_id], |r| {
                // Columns: id, timestamp_ms, duration_ms, data
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(3)?))
            })
            .optional()?;

        match last {
            Some((last_id, last_ts, last_data)) if last_ts == ev.timestamp_ms && last_data == ev.data => {
                stmts.event_extend.execute(params![last_id, ev.duration_ms])?;
                merged += 1;
            }
            _ => {
                stmts.event_insert.execute(params![bucket_id, ev.timestamp_ms, ev.duration_ms, ev.data])?;
                inserted += 1;
            }
        }
    }

    Ok((inserted, merged))
}

// ---------------------------------------------------------------------------
// Tests: heartbeat merge + schema behaviour on a temp DB
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    /// Open a uniquely-named temp DB; returns (db handle, join handle, path).
    fn test_db(name: &str) -> (Db, std::thread::JoinHandle<()>, PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "time-tracker-test-{}-{}-{}.db",
            name,
            std::process::id(),
            COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        remove_db_files(&path);
        let (db, handle) = Db::open(&path).expect("open test db");
        (db, handle, path)
    }

    fn remove_db_files(path: &Path) {
        let _ = fs::remove_file(path);
        let _ = fs::remove_file(format!("{}-wal", path.display()));
        let _ = fs::remove_file(format!("{}-shm", path.display()));
    }

    fn ev(ts: i64, dur: i64, data: &str) -> RawEvent {
        RawEvent { timestamp_ms: ts, duration_ms: dur, data: data.to_string() }
    }

    #[tokio::test]
    async fn heartbeat_merge_extends_last_event() {
        let (db, handle, path) = test_db("merge");

        // First event: inserted.
        let (ins, mer) = db
            .ingest("aw-watcher-window", vec![ev(1000, 500, r#"{"app":"Chrome","title":"t"}"#)])
            .await
            .unwrap();
        assert_eq!((ins, mer), (1, 0));

        // Same ts + same data, longer duration → merged, duration extended.
        let (ins, mer) = db
            .ingest("aw-watcher-window", vec![ev(1000, 2500, r#"{"app":"Chrome","title":"t"}"#)])
            .await
            .unwrap();
        assert_eq!((ins, mer), (0, 1));

        // Same ts + same data, SHORTER duration → merged but duration keeps max.
        let (ins, mer) = db
            .ingest("aw-watcher-window", vec![ev(1000, 100, r#"{"app":"Chrome","title":"t"}"#)])
            .await
            .unwrap();
        assert_eq!((ins, mer), (0, 1));

        let last = db.last_event("aw-watcher-window").unwrap().unwrap();
        assert_eq!(last.timestamp_ms, 1000);
        assert_eq!(last.duration_ms, 2500);

        // Different data at same ts → new row inserted.
        let (ins, mer) = db
            .ingest("aw-watcher-window", vec![ev(1000, 300, r#"{"app":"Firefox","title":"t"}"#)])
            .await
            .unwrap();
        assert_eq!((ins, mer), (1, 0));

        // Different ts, same data → new row inserted.
        let (ins, mer) = db
            .ingest("aw-watcher-window", vec![ev(2000, 300, r#"{"app":"Firefox","title":"t"}"#)])
            .await
            .unwrap();
        assert_eq!((ins, mer), (1, 0));

        // Bucket auto-created with the pinned type.
        let buckets = db.list_buckets().unwrap();
        assert_eq!(buckets.len(), 1);
        assert_eq!(buckets[0].id, "aw-watcher-window");
        assert_eq!(buckets[0].r#type.as_deref(), Some("currentwindow"));

        drop(db);
        let _ = handle.join();
        remove_db_files(&path);
    }

    #[tokio::test]
    async fn batch_ingest_counts_are_exact() {
        let (db, handle, path) = test_db("batch");

        let events = vec![
            ev(100, 50, r#"{"app":"A"}"#),
            ev(200, 50, r#"{"app":"B"}"#),
            ev(300, 50, r#"{"app":"A"}"#),
        ];
        let (ins, mer) = db.ingest("aw-watcher-web", events).await.unwrap();
        assert_eq!((ins, mer), (3, 0));

        // The bucket's last event is ts=300 with data {"app":"A"} → merge.
        let (ins, mer) = db
            .ingest("aw-watcher-web", vec![ev(300, 90, r#"{"app":"A"}"#)])
            .await
            .unwrap();
        assert_eq!((ins, mer), (0, 1));

        let all = db.get_events("aw-watcher-web", 0, 10_000, 100).unwrap();
        assert_eq!(all.len(), 3);

        drop(db);
        let _ = handle.join();
        remove_db_files(&path);
    }

    #[tokio::test]
    async fn delete_and_purge_work() {
        let (db, handle, path) = test_db("del");

        db.ingest(
            "aw-watcher-afk",
            vec![ev(1_000, 500, r#"{"status":"idle"}"#), ev(5_000, 500, r#"{"status":"not-idle"}"#)],
        )
        .await
        .unwrap();

        let deleted = db.delete_events("aw-watcher-afk", 900, 1_600).await.unwrap();
        assert_eq!(deleted, 1);

        // Remaining event is ts=5000 → purge cutoff must be above it.
        let purged = db.purge(6_000).await.unwrap();
        assert_eq!(purged, 1);

        let remaining = db.get_events("aw-watcher-afk", 0, 100_000, 100).unwrap();
        assert!(remaining.is_empty());

        drop(db);
        let _ = handle.join();
        remove_db_files(&path);
    }

    #[test]
    fn bucket_defaults_cover_pinned_ids() {
        assert_eq!(bucket_defaults("aw-watcher-window").1, "currentwindow");
        assert_eq!(bucket_defaults("aw-watcher-afk").1, "afkstatus");
        assert_eq!(bucket_defaults("aw-watcher-web").1, "web.tab.current");
    }
}