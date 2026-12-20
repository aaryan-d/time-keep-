//! Local SQLite cache (`agent.db`): WAL mode, batched writes on a dedicated
//! writer thread, separate reader connection so queries never block ingests.
//!
//! Three tables:
//! - `events`         — recent-activity ring (7 days) backing `/current` and
//!                     `/summary` instantly, WITHOUT any server round-trip.
//! - `forward_queue`  — every recorded event also lands here until the relay
//!                     successfully POSTs it to the main server (offline-safe).
//! - `meta`           — key/value state (persisted auto-generated device_id).
//!
//! Heartbeat merge (pinned v1 semantics, plan §13): on ingest, the cache rows
//! at the EXACT `timestamp_ms` of the incoming event (same bucket) are
//! candidates — the first whose `data` is CANONICALLY equal (parsed +
//! re-serialized with sorted keys, so re-emissions whose keys arrive in a
//! DIFFERENT order still match) is extended (`duration_ms = max(existing,
//! incoming)`) and counts as merged; the first whose data is stored-data-plus-
//! enrichment-keys (a LATE-DETAIL arrival — audit finding 5) also MERGES: the
//! richer data wins and duration extends to max. Nothing matching → insert a
//! new row. Cache writes and queue appends happen in ONE transaction per
//! flush, so nothing is ever cached-but-not-queued (or vice versa).
//!
//! CONCURRENT TABS (multi-tab web events): the extension emits web events for
//! MULTIPLE concurrently-active tabs (focused + audible/playing), each with its
//! own open/close segment and url/title/detail. Exact-ts candidates (NOT "the
//! stream's last row" — the server's §20.1 S4 rule, mirrored here) keep the
//! per-tab rows distinct: a heartbeat merges into ITS OWN tab's row even when
//! another tab's row shares the timestamp, and rows of different tabs never
//! collapse — only same (bucket, ts, data) or same-tab late-detail pairs merge.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use tokio::sync::oneshot;

/// Flush cadence for the write buffer. Kept short (2 s) because extension
/// ingests await exact counts; volume is low (~1-2 rows/s from watchers).
const FLUSH_INTERVAL: Duration = Duration::from_secs(2);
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

/// An event as read back from the cache (data parsed).
#[derive(Debug, Clone, serde::Serialize)]
pub struct EventRow {
    pub id: i64,
    pub bucket_id: String,
    pub timestamp_ms: i64,
    pub duration_ms: i64,
    pub data: Value,
}

/// A row of the offline forward queue (data kept as the raw JSON string).
#[derive(Debug, Clone)]
pub struct QueuedEvent {
    pub id: i64,
    pub bucket: String,
    pub timestamp_ms: i64,
    pub duration_ms: i64,
    pub data: String,
}

/// Result of a §21.7 legacy-data import: how many rows were copied from the
/// legacy `agent.db` (meta / forward queue / cache ring).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImportStats {
    pub meta: usize,
    pub queued: usize,
    pub events: usize,
}

/// Messages sent to the writer thread. Ops that carry a reply channel let the
/// caller get exact counts (or an error) once its work is committed; watcher
/// emits pass `None` and are fire-and-forget.
enum WriteOp {
    /// Cache-merge into `events` AND append raw rows to `forward_queue`.
    Record {
        bucket_id: String,
        events: Vec<RawEvent>,
        reply: Option<oneshot::Sender<Result<(usize, usize), String>>>,
    },
    QueueDelete {
        ids: Vec<i64>,
        reply: oneshot::Sender<Result<usize, String>>,
    },
    /// Retention purge of the events ring (cache only; queue is never purged).
    Purge {
        before_ms: i64,
        reply: Option<oneshot::Sender<Result<usize, String>>>,
    },
    SetMeta {
        key: String,
        value: String,
        reply: Option<oneshot::Sender<Result<(), String>>>,
    },
    /// Awaited no-op that forces the writer to commit all buffered ops. The
    /// relay calls it before peeking the queue so a flush sees every committed
    /// row (no residue left behind between cycles).
    Sync {
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// §21.7: one-shot import of a legacy `agent.db` (from an unwritable data
    /// dir that the agent had to fall back from) into this DB — meta rows, the
    /// whole forward queue, and the cache ring. Awaited (forces an immediate
    /// flush) so the caller knows the import landed before starting reconcile.
    ImportLegacy {
        legacy_path: PathBuf,
        reply: oneshot::Sender<Result<ImportStats, String>>,
    },
}

/// Prepared statements owned by the writer thread (prepared once, reused).
struct WriteStmts<'c> {
    event_insert: rusqlite::Statement<'c>,
    /// All cache rows at the EXACT timestamp of an incoming event (per bucket,
    /// insertion order) — heartbeat merge targets the event's OWN row, so
    /// concurrent per-tab web rows sharing a timestamp never collapse.
    event_at_ts: rusqlite::Statement<'c>,
    event_extend: rusqlite::Statement<'c>,
    /// Late-detail merge: richer data wins + duration extends to max (audit finding 5).
    event_merge_detail: rusqlite::Statement<'c>,
    queue_insert: rusqlite::Statement<'c>,
    queue_delete: rusqlite::Statement<'c>,
    purge_events: rusqlite::Statement<'c>,
    meta_upsert: rusqlite::Statement<'c>,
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
            .name("agent-db-writer".into())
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

    /// Cache-merge + queue a batch of events into `bucket_id`. Returns
    /// (inserted, merged). Awaits the flush, so counts are exact.
    pub async fn record(&self, bucket_id: &str, events: Vec<RawEvent>) -> Result<(usize, usize), String> {
        if events.is_empty() {
            return Ok((0, 0));
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        self.writer_tx
            .send(WriteOp::Record { bucket_id: bucket_id.to_string(), events, reply: Some(reply_tx) })
            .map_err(|_| "writer thread is gone".to_string())?;
        reply_rx.await.map_err(|_| "writer thread dropped the reply".to_string())?
    }

    /// Fire-and-forget record for watchers: ordering is preserved by the
    /// single writer channel; no reply is awaited (counts aren't needed).
    pub fn record_fire_forget(&self, bucket_id: &str, event: RawEvent) -> bool {
        self.writer_tx
            .send(WriteOp::Record {
                bucket_id: bucket_id.to_string(),
                events: vec![event],
                reply: None,
            })
            .is_ok()
    }

    /// Delete forwarded queue rows by id (after a successful relay POST).
    pub async fn queue_delete(&self, ids: Vec<i64>) -> Result<usize, String> {
        if ids.is_empty() {
            return Ok(0);
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        self.writer_tx
            .send(WriteOp::QueueDelete { ids, reply: reply_tx })
            .map_err(|_| "writer thread is gone".to_string())?;
        reply_rx.await.map_err(|_| "writer thread dropped the reply".to_string())?
    }

    /// Retention purge of the events ring (cache only). Fire-and-forget.
    pub fn purge_fire_forget(&self, before_ms: i64) -> bool {
        self.writer_tx.send(WriteOp::Purge { before_ms, reply: None }).is_ok()
    }

    /// Retention purge that awaits the flush; returns the deleted count.
    pub async fn purge(&self, before_ms: i64) -> Result<usize, String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.writer_tx
            .send(WriteOp::Purge { before_ms, reply: Some(reply_tx) })
            .map_err(|_| "writer thread is gone".to_string())?;
        reply_rx.await.map_err(|_| "writer thread dropped the reply".to_string())?
    }

    /// Persist one meta value (used for the auto-generated device_id).
    pub async fn set_meta(&self, key: &str, value: &str) -> Result<(), String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.writer_tx
            .send(WriteOp::SetMeta { key: key.to_string(), value: value.to_string(), reply: Some(reply_tx) })
            .map_err(|_| "writer thread is gone".to_string())?;
        reply_rx.await.map_err(|_| "writer thread dropped the reply".to_string())?
    }

    /// Force the writer thread to commit all buffered ops and await the commit.
    /// Used by the relay before peeking the queue so every flush drains fully.
    pub async fn sync(&self) -> Result<(), String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.writer_tx
            .send(WriteOp::Sync { reply: reply_tx })
            .map_err(|_| "writer thread is gone".to_string())?;
        reply_rx.await.map_err(|_| "writer thread dropped the reply".to_string())?
    }

    /// §21.7: import meta + forward queue + cache ring from a legacy `agent.db`
    /// (the one in the data dir the agent had to fall back FROM). Used when the
    /// resolved data dir was unwritable (e.g. a Program Files install running
    /// unelevated) and the agent fell back to `%LOCALAPPDATA%\ActivityTimer\db`:
    /// without this, the forward queue (un-relayed events), the cache ring
    /// (idle-backfill state + `/current`) and the device identity would all be
    /// lost with the old dir. The legacy DB is staged to a writable temp copy
    /// first (the legacy dir may be read-only, and a WAL-mode DB can need write
    /// access for recovery); rows are copied verbatim — queue/cache ids are
    /// regenerated (they are local-only). Errors are returned to the caller,
    /// which treats them as non-fatal (the agent runs with a fresh DB anyway).
    pub async fn import_legacy_data(&self, legacy_path: &Path) -> Result<ImportStats, String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.writer_tx
            .send(WriteOp::ImportLegacy { legacy_path: legacy_path.to_path_buf(), reply: reply_tx })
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

    /// Number of events waiting in the offline forward queue.
    pub fn queue_count(&self) -> i64 {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare("SELECT COUNT(*) FROM forward_queue")?;
            stmt.query_row([], |r| r.get::<_, i64>(0))
        })
        .unwrap_or(0)
    }

    /// Oldest N queue rows (peek — rows stay until `queue_delete` confirms a
    /// successful relay POST).
    pub fn peek_queue(&self, limit: i64) -> Result<Vec<QueuedEvent>, String> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, bucket, timestamp_ms, duration_ms, data FROM forward_queue \
                 ORDER BY id ASC LIMIT ?1",
            )?;
            let rows = stmt
                .query_map(params![limit], |r| {
                    Ok(QueuedEvent {
                        id: r.get::<_, i64>(0)?,
                        bucket: r.get::<_, String>(1)?,
                        timestamp_ms: r.get::<_, i64>(2)?,
                        duration_ms: r.get::<_, i64>(3)?,
                        data: r.get::<_, String>(4)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<String>, String> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare("SELECT value FROM meta WHERE key = ?1")?;
            stmt.query_row(params![key], |r| r.get::<_, String>(0)).optional()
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

    /// §21.2: end timestamp of the MOST RECENT recorded event —
    /// `MAX(timestamp_ms + duration_ms)` across every bucket, considering BOTH
    /// the events cache ring AND the forward queue. This is the agent's "last
    /// recorded activity" point, used at startup to detect an off→on gap
    /// (shutdown / long absence): `gap = now − last_activity_end_ms`. An OPEN
    /// (duration-0) row contributes its start timestamp (the best available
    /// estimate of when activity last reached the cache). None when both are
    /// empty.
    ///
    /// The forward queue is included because it is NEVER purged, while the
    /// events ring is purged after `CACHE_RING_DAYS`. In the common case the
    /// two agree (every event lands in both), so this is a no-op change — but
    /// it keeps gap detection correct when the ring was purged (agent offline
    /// longer than the retention window) while un-relayed events remain queued,
    /// and after a §21.7 legacy import where the ring may lag the queue.
    pub fn last_activity_end_ms(&self) -> Result<Option<i64>, String> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(
                "SELECT MAX(end_ms) FROM ( \
                     SELECT timestamp_ms + duration_ms AS end_ms FROM events \
                     UNION ALL \
                     SELECT timestamp_ms + duration_ms AS end_ms FROM forward_queue \
                 )",
            )?;
            stmt.query_row([], |r| r.get::<_, Option<i64>>(0))
        })
    }

    /// Most recent events of a bucket, NEWEST FIRST (`timestamp_ms DESC, id DESC`).
    /// Powers the `/api/v1/web-events` inspection endpoint so a user can verify
    /// ON THEIR MACHINE what detail is stored per row (diagnose whether detail
    /// lands on rows).
    pub fn recent_events(&self, bucket_id: &str, limit: i64) -> Result<Vec<EventRow>, String> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, bucket_id, timestamp_ms, duration_ms, data FROM events \
                 WHERE bucket_id = ?1 ORDER BY timestamp_ms DESC, id DESC LIMIT ?2",
            )?;
            let rows = stmt
                .query_map(params![bucket_id, limit], |r| Ok(row_to_event(r)?))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// All cached events overlapping [start_ms, end_ms] across every bucket.
    /// Duration-0 rows (open segments — §16.2 emission model) are always included:
    /// they may have started before the range and count as ongoing up to `end`
    /// (handled in summarize); older duration-0 rows clip away harmlessly.
    pub fn all_events_in_range(&self, start_ms: i64, end_ms: i64) -> Result<Vec<EventRow>, String> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, bucket_id, timestamp_ms, duration_ms, data FROM events \
                 WHERE timestamp_ms <= ?1 AND (timestamp_ms + duration_ms >= ?2 OR duration_ms = 0) \
                 ORDER BY timestamp_ms ASC, id ASC",
            )?;
            let rows = stmt
                .query_map(params![end_ms, start_ms], |r| Ok(row_to_event(r)?))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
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
         PRAGMA cache_size = -2000; \
         PRAGMA journal_size_limit = 16777216; \
         PRAGMA busy_timeout = 2000;",
    )?;
    Ok(())
}

fn init_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS events ( \
             id INTEGER PRIMARY KEY AUTOINCREMENT, \
             bucket_id TEXT NOT NULL, \
             timestamp_ms INTEGER NOT NULL, \
             duration_ms INTEGER NOT NULL, \
             data TEXT NOT NULL \
         ); \
         CREATE INDEX IF NOT EXISTS idx_events_bucket_ts ON events(bucket_id, timestamp_ms); \
         CREATE TABLE IF NOT EXISTS forward_queue ( \
             id INTEGER PRIMARY KEY AUTOINCREMENT, \
             bucket TEXT NOT NULL, \
             timestamp_ms INTEGER NOT NULL, \
             duration_ms INTEGER NOT NULL, \
             data TEXT NOT NULL, \
             created_ms INTEGER NOT NULL \
         ); \
         CREATE TABLE IF NOT EXISTS meta ( \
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

/// Writer thread main loop: block for the next op (no timer wakeups while idle —
/// messages wake `recv` immediately), then collect further ops into one
/// transaction for up to ~2 s or until 100 rows are buffered. Ops that await a
/// reply force an immediate flush so callers (extension ingest, queue deletes)
/// never wait for the batch window.
fn writer_loop(conn: Connection, rx: Receiver<WriteOp>) {
    let mut stmts = match prepare_writer_stmts(&conn) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[db] failed to prepare writer statements: {e}");
            return;
        }
    };

    loop {
        // First op blocks indefinitely — the thread sleeps through idle periods
        // instead of re-arming a 2 s timer (E3: minimal wakeups). A send wakes it
        // immediately, so no latency is added to any op.
        let first = match rx.recv() {
            Ok(op) => op,
            Err(_) => break, // channel disconnected → drain + exit
        };

        let mut batch: Vec<WriteOp> = vec![first];
        let mut rows = op_row_count(&batch[0]);
        let mut forces_flush = op_needs_reply(&batch[0]);
        let started = Instant::now();

        // Collect more ops until the row limit or the flush interval elapses.
        while !forces_flush && rows < FLUSH_ROW_LIMIT && started.elapsed() < FLUSH_INTERVAL {
            let wait = FLUSH_INTERVAL.saturating_sub(started.elapsed());
            match rx.recv_timeout(wait) {
                Ok(op) => {
                    rows += op_row_count(&op);
                    let needs_reply = op_needs_reply(&op);
                    batch.push(op);
                    if needs_reply {
                        forces_flush = true;
                        break;
                    }
                }
                Err(_) => break, // timeout or disconnect — the flush below still runs
            }
        }

        flush_batch(&mut stmts, &conn, batch);
        // Keep the WAL small (passive, never blocks writers).
        let _ = conn.execute("PRAGMA wal_checkpoint(PASSIVE)", []);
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

    let mut deferred: Vec<(Option<DeferredReply>, OpResult)> = Vec::new();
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
                crate::metrics::bump_db_commit(); // E4 wakeup-proxy counter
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
    Record(oneshot::Sender<Result<(usize, usize), String>>),
    Count(oneshot::Sender<Result<usize, String>>),
    Unit(oneshot::Sender<Result<(), String>>),
    Import(oneshot::Sender<Result<ImportStats, String>>),
}

/// Outcome of one op, delivered to its caller after commit.
enum OpResult {
    InsertedMerge { inserted: usize, merged: usize },
    Count(usize),
    Unit,
    Imported(ImportStats),
    Err(String),
}

fn deliver(reply: Option<DeferredReply>, result: OpResult) {
    let Some(reply) = reply else { return }; // fire-and-forget ops
    match (reply, result) {
        (DeferredReply::Record(tx), OpResult::InsertedMerge { inserted, merged }) => {
            let _ = tx.send(Ok((inserted, merged)));
        }
        (DeferredReply::Count(tx), OpResult::Count(n)) => {
            let _ = tx.send(Ok(n));
        }
        (DeferredReply::Unit(tx), OpResult::Unit) => {
            let _ = tx.send(Ok(()));
        }
        (DeferredReply::Import(tx), OpResult::Imported(stats)) => {
            let _ = tx.send(Ok(stats));
        }
        // Errors (or any shape mismatch) → send the error on whatever channel we have.
        (tx, other) => {
            let msg = match other {
                OpResult::Err(m) => m,
                _ => "internal error: unexpected op result".to_string(),
            };
            match tx {
                DeferredReply::Record(t) => {
                    let _ = t.send(Err(msg));
                }
                DeferredReply::Count(t) => {
                    let _ = t.send(Err(msg));
                }
                DeferredReply::Unit(t) => {
                    let _ = t.send(Err(msg));
                }
                DeferredReply::Import(t) => {
                    let _ = t.send(Err(msg));
                }
            }
        }
    }
}

fn op_row_count(op: &WriteOp) -> usize {
    match op {
        WriteOp::Record { events, .. } => events.len(),
        _ => 1,
    }
}

/// True when the caller awaits a reply — such ops flush immediately instead of
/// waiting for the batch window.
fn op_needs_reply(op: &WriteOp) -> bool {
    match op {
        WriteOp::Record { reply, .. } => reply.is_some(),
        WriteOp::Purge { reply, .. } => reply.is_some(),
        WriteOp::QueueDelete { .. } | WriteOp::SetMeta { .. } | WriteOp::Sync { .. } | WriteOp::ImportLegacy { .. } => true, // always awaited
    }
}

/// Reply to an op that never got executed (pre-transaction failure or abort).
fn fail_op(op: WriteOp, msg: &str) {
    match op {
        WriteOp::Record { reply, .. } => {
            if let Some(reply) = reply {
                let _ = reply.send(Err(msg.to_string()));
            }
        }
        WriteOp::QueueDelete { reply, .. } => {
            let _ = reply.send(Err(msg.to_string()));
        }
        WriteOp::Purge { reply, .. } => {
            if let Some(reply) = reply {
                let _ = reply.send(Err(msg.to_string()));
            }
        }
        WriteOp::SetMeta { reply, .. } => {
            if let Some(reply) = reply {
                let _ = reply.send(Err(msg.to_string()));
            }
        }
        WriteOp::Sync { reply, .. } => {
            let _ = reply.send(Err(msg.to_string()));
        }
        WriteOp::ImportLegacy { reply, .. } => {
            let _ = reply.send(Err(msg.to_string()));
        }
    }
}

fn prepare_writer_stmts<'c>(conn: &'c Connection) -> rusqlite::Result<WriteStmts<'c>> {
    Ok(WriteStmts {
        event_insert: conn.prepare(
            "INSERT INTO events(bucket_id, timestamp_ms, duration_ms, data) VALUES(?1, ?2, ?3, ?4)",
        )?,
        // Exact-starttime candidate lookup (server §20.1 S4 mirror): every
        // cached row at this bucket's exact timestamp — concurrent per-tab
        // web rows each get their own merge target instead of the "last row".
        event_at_ts: conn.prepare(
            "SELECT id, data FROM events WHERE bucket_id = ?1 AND timestamp_ms = ?2 ORDER BY id",
        )?,
        event_extend: conn.prepare("UPDATE events SET duration_ms = MAX(duration_ms, ?2) WHERE id = ?1")?,
        event_merge_detail: conn.prepare(
            "UPDATE events SET duration_ms = MAX(duration_ms, ?2), data = ?3 WHERE id = ?1"
        )?,
        queue_insert: conn.prepare(
            "INSERT INTO forward_queue(bucket, timestamp_ms, duration_ms, data, created_ms) \
             VALUES(?1, ?2, ?3, ?4, ?5)",
        )?,
        queue_delete: conn.prepare("DELETE FROM forward_queue WHERE id = ?1")?,
        purge_events: conn.prepare("DELETE FROM events WHERE timestamp_ms < ?1")?,
        meta_upsert: conn.prepare(
            "INSERT INTO meta(key, value) VALUES(?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )?,
    })
}

/// Run one op inside the open transaction. The reply is deferred until commit;
/// returns `Some(error)` when the batch must be rolled back.
fn run_op<'c>(
    stmts: &mut WriteStmts<'c>,
    op: WriteOp,
    out: &mut Vec<(Option<DeferredReply>, OpResult)>,
) -> Option<String> {
    match op {
        WriteOp::Record { bucket_id, events, reply } => match record_events(stmts, &bucket_id, &events) {
            Ok((inserted, merged)) => {
                out.push((reply.map(DeferredReply::Record), OpResult::InsertedMerge { inserted, merged }));
                None
            }
            Err(e) => {
                let msg = e.to_string();
                out.push((reply.map(DeferredReply::Record), OpResult::Err(msg.clone())));
                Some(msg)
            }
        },
        WriteOp::QueueDelete { ids, reply } => {
            let mut deleted = 0usize;
            for id in &ids {
                match stmts.queue_delete.execute(params![id]) {
                    Ok(n) => deleted += n,
                    Err(e) => {
                        let msg = e.to_string();
                        out.push((Some(DeferredReply::Count(reply)), OpResult::Err(msg.clone())));
                        return Some(msg);
                    }
                }
            }
            out.push((Some(DeferredReply::Count(reply)), OpResult::Count(deleted)));
            None
        }
        WriteOp::Purge { before_ms, reply } => match stmts.purge_events.execute(params![before_ms]) {
            Ok(n) => {
                out.push((reply.map(DeferredReply::Count), OpResult::Count(n)));
                None
            }
            Err(e) => {
                let msg = e.to_string();
                out.push((reply.map(DeferredReply::Count), OpResult::Err(msg.clone())));
                Some(msg)
            }
        },
        WriteOp::SetMeta { key, value, reply } => match stmts.meta_upsert.execute(params![key, value]) {
            Ok(_) => {
                out.push((reply.map(DeferredReply::Unit), OpResult::Unit));
                None
            }
            Err(e) => {
                let msg = e.to_string();
                out.push((reply.map(DeferredReply::Unit), OpResult::Err(msg.clone())));
                Some(msg)
            }
        },
        // No-op inside the transaction — its only job is to force the batch
        // (buffered ops collected before it) to commit.
        WriteOp::Sync { reply } => {
            out.push((Some(DeferredReply::Unit(reply)), OpResult::Unit));
            None
        }
        WriteOp::ImportLegacy { legacy_path, reply } => match import_legacy_into(stmts, &legacy_path) {
            Ok(stats) => {
                out.push((Some(DeferredReply::Import(reply)), OpResult::Imported(stats)));
                None
            }
            Err(e) => {
                out.push((Some(DeferredReply::Import(reply)), OpResult::Err(e.clone())));
                Some(e)
            }
        },
    }
}

/// §21.7: one-shot import implementation (runs on the writer thread, inside
/// the batch transaction). The legacy DB is staged to a writable temp copy —
/// the legacy dir may be read-only, and a WAL-mode DB can need write access
/// for recovery — then its `meta` / `forward_queue` / `events` rows are copied
/// verbatim into this DB (queue/cache ids regenerate; they are local-only).
/// Returns the per-table row counts. Any error aborts the whole import (the
/// batch transaction rolls back) — the caller treats it as non-fatal and runs
/// with a fresh database.
fn import_legacy_into(stmts: &mut WriteStmts<'_>, legacy_path: &Path) -> Result<ImportStats, String> {
    // Nothing to import when the legacy DB is absent (e.g. the unwritable dir
    // never held a database) — bail BEFORE creating any staging dir.
    if !legacy_path.is_file() {
        return Err(format!("legacy database {} not found", legacy_path.display()));
    }

    // Stage the legacy DB (plus any WAL companions) into a writable temp dir:
    // the legacy dir may be read-only, and a WAL-mode DB can need write access
    // for recovery, so we copy it somewhere writable and import from the copy.
    let staging = std::env::temp_dir().join(format!(
        "activity-timer-agent-import-{}-{}",
        std::process::id(),
        now_ms()
    ));
    fs::create_dir_all(&staging).map_err(|e| format!("create staging dir {}: {e}", staging.display()))?;

    let result = (|| -> Result<ImportStats, String> {
        let staged_db = staging.join("legacy.db");
        fs::copy(legacy_path, &staged_db).map_err(|e| format!("copy legacy {}: {e}", legacy_path.display()))?;
        // Best-effort WAL companions: a stale -wal/-shm may hold un-checkpointed
        // frames; copying them lets SQLite recover them in the writable staging dir.
        for suffix in ["-wal", "-shm"] {
            let src = PathBuf::from(format!("{}{}", legacy_path.display(), suffix));
            if src.is_file() {
                let dst = PathBuf::from(format!("{}{}", staged_db.display(), suffix));
                let _ = fs::copy(&src, &dst);
            }
        }

        // The staged copy exists (just copied) — open it read-write for the
        // recovery + scan. `Connection::open` uses READWRITE|CREATE, which is
        // exactly right here.
        let conn = Connection::open(&staged_db).map_err(|e| format!("open staged {}: {e}", staged_db.display()))?;
        let mut stats = ImportStats::default();

        // meta (device_id, extension_seen, …) — upsert so an existing key here
        // is refreshed from the legacy DB.
        {
            let mut stmt = conn
                .prepare("SELECT key, value FROM meta ORDER BY key")
                .map_err(|e| format!("legacy meta query: {e}"))?;
            let mut rows = stmt.query([]).map_err(|e| format!("legacy meta scan: {e}"))?;
            while let Some(row) = rows.next().map_err(|e| format!("legacy meta row: {e}"))? {
                let key: String = row.get(0).map_err(|e| e.to_string())?;
                let value: String = row.get(1).map_err(|e| e.to_string())?;
                stmts.meta_upsert.execute(params![key, value]).map_err(|e| e.to_string())?;
                stats.meta += 1;
            }
        }
        // forward_queue — the durable record of events not yet relayed. Copied
        // in id order so the relay's oldest-first peek stays meaningful.
        {
            let mut stmt = conn
                .prepare("SELECT bucket, timestamp_ms, duration_ms, data, created_ms FROM forward_queue ORDER BY id")
                .map_err(|e| format!("legacy queue query: {e}"))?;
            let mut rows = stmt.query([]).map_err(|e| format!("legacy queue scan: {e}"))?;
            while let Some(row) = rows.next().map_err(|e| format!("legacy queue row: {e}"))? {
                let bucket: String = row.get(0).map_err(|e| e.to_string())?;
                let ts: i64 = row.get(1).map_err(|e| e.to_string())?;
                let dur: i64 = row.get(2).map_err(|e| e.to_string())?;
                let data: String = row.get(3).map_err(|e| e.to_string())?;
                let created: i64 = row.get(4).map_err(|e| e.to_string())?;
                stmts.queue_insert.execute(params![bucket, ts, dur, data, created]).map_err(|e| e.to_string())?;
                stats.queued += 1;
            }
        }
        // events cache ring — verbatim rows (already heartbeat-merged); this is
        // what powers /current, /summary and the §21.2 gap reconciliation.
        {
            let mut stmt = conn
                .prepare("SELECT bucket_id, timestamp_ms, duration_ms, data FROM events ORDER BY id")
                .map_err(|e| format!("legacy events query: {e}"))?;
            let mut rows = stmt.query([]).map_err(|e| format!("legacy events scan: {e}"))?;
            while let Some(row) = rows.next().map_err(|e| format!("legacy events row: {e}"))? {
                let bucket: String = row.get(0).map_err(|e| e.to_string())?;
                let ts: i64 = row.get(1).map_err(|e| e.to_string())?;
                let dur: i64 = row.get(2).map_err(|e| e.to_string())?;
                let data: String = row.get(3).map_err(|e| e.to_string())?;
                stmts.event_insert.execute(params![bucket, ts, dur, data]).map_err(|e| e.to_string())?;
                stats.events += 1;
            }
        }
        Ok(stats)
    })();

    // Always remove the staging dir (Ok or Err) — no temp-dir leaks.
    let _ = fs::remove_dir_all(&staging);
    result
}

/// Heartbeat-merge ingest into the cache + raw append to the forward queue:
/// every cached row at the event's EXACT timestamp is a candidate (server
/// §20.1 S4 mirror — concurrent per-tab web rows each own their row). The
/// first candidate whose data is CANONICALLY equal (sorted-key JSON, so a
/// re-emit with reordered keys still matches) extends duration (max) and
/// counts as merged; the first whose data is stored-data-plus-enrichment-keys
/// (late detail/browser arrival, audit finding 5) merges too (richer data
/// wins, duration extends to max). Nothing matching → insert. Rows of
/// DIFFERENT tabs (different url/title/detail) never collapse — only same
/// (bucket, ts, data) or same-tab late-detail pairs merge. Every event also
/// gets a queue row (the server re-merges on its side). Returns
/// (inserted, merged).
fn record_events<'c>(
    stmts: &mut WriteStmts<'c>,
    bucket_id: &str,
    events: &[RawEvent],
) -> Result<(usize, usize), rusqlite::Error> {
    let mut inserted = 0usize;
    let mut merged = 0usize;

    for ev in events {
        // Candidate rows at the EXACT timestamp of this event (same bucket).
        let candidates: Vec<(i64, String)> = stmts
            .event_at_ts
            .query_map(params![bucket_id, ev.timestamp_ms], |r| {
                // Columns: id, data
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let mut merged_this = false;
        for (row_id, last_data) in &candidates {
            if canonical_data(last_data) == canonical_data(&ev.data) {
                // Heartbeat repeat — canonical (sorted-key) equality, so a
                // re-emit whose JSON keys arrive in a DIFFERENT order still
                // merges instead of inserting a duplicate row. This is the
                // event's OWN tab row: a concurrent tab's row at the same ts
                // never steals the merge (it has different data).
                stmts.event_extend.execute(params![row_id, ev.duration_ms])?;
                merged += 1;
                merged_this = true;
                break;
            }
            if is_late_detail_extension(last_data, &ev.data) {
                // Late-detail arrival (audit finding 5): same ts, incoming
                // data = the candidate's data PLUS detail/detail_kind/browser
                // keys → MERGE into that row (richer data wins, duration
                // extends to max). Map-based comparison is key-order
                // insensitive and works when the stored row already carries
                // enrichment keys (e.g. `browser`).
                stmts.event_merge_detail.execute(params![row_id, ev.duration_ms, &ev.data])?;
                merged += 1;
                merged_this = true;
                break;
            }
        }
        if !merged_this {
            // No candidate matched — a genuinely different event (another tab's
            // row, changed values, other extra keys) → its own new row.
            stmts.event_insert.execute(params![bucket_id, ev.timestamp_ms, ev.duration_ms, ev.data])?;
            inserted += 1;
        }

        // Raw row for the forward queue (server-side merge handles duplicates).
        stmts.queue_insert.execute(params![bucket_id, ev.timestamp_ms, ev.duration_ms, ev.data, now_ms()])?;
    }

    Ok((inserted, merged))
}

/// Canonical form of a stored `data` JSON string: parsed and re-serialized so
/// OBJECT KEYS come out in sorted order (serde_json's object is a BTreeMap) —
/// two payloads that differ only in key order canonicalize to the SAME string.
/// Unparseable payloads keep the raw string (compared verbatim). Shared by the
/// cache merge (`record_events`) and the relay's queue-batch collapse
/// (`relay::merge_batch`) so both sides detect "same event" identically.
pub fn canonical_data(data: &str) -> String {
    match serde_json::from_str::<Value>(data) {
        Ok(v) => v.to_string(),
        Err(_) => data.to_string(),
    }
}

/// Enrichment keys that may arrive late as a detail re-emit (§20.1 S11):
/// website detail (`detail`/`detail_kind`) plus `browser` (shipped by
/// extensions on web events). The key list mirrors server/src/db.rs
/// DETAIL_LIKE_KEYS so agent and server collapse the same rows identically (an
/// agent-only insert on one side would double-count the interval in the other
/// side's summaries). Shared by the cache merge (`record_events`) and the
/// relay's queue-batch collapse (`relay::merge_batch`) so both sides detect
/// "same event" identically.
pub const DETAIL_LIKE_KEYS: [&str; 3] = ["detail", "detail_kind", "browser"];

/// True when `new` is `old` PLUS late-arriving enrichment keys only (audit
/// finding 5): every old key/value present unchanged in new, and any extra
/// keys limited to `DETAIL_LIKE_KEYS` — the extension's content-script channel
/// detail and browser brand can arrive after the base event was cached. Both
/// payloads must be JSON objects. Such an arrival MERGES into the existing row
/// instead of inserting a duplicate overlapping one; anything else (changed
/// values, other extra keys, fewer keys) falls through to a plain insert.
/// Comparison is MAP-BASED, so it is insensitive to JSON key order, and works
/// when the stored row already carries enrichment keys (e.g. `browser`): the
/// re-emit only needs to ADD detail-like keys on top of everything stored.
pub fn is_detail_extension(old: &Value, new: &Value) -> bool {
    let (Some(old_map), Some(new_map)) = (old.as_object(), new.as_object()) else {
        return false;
    };
    if new_map.len() <= old_map.len() {
        return false; // no enrichment keys added (canonical-equal duplicates merge earlier)
    }
    for (key, value) in old_map {
        if new_map.get(key) != Some(value) {
            return false; // an existing field changed — not a late-detail arrival
        }
    }
    new_map.keys().all(|key| old_map.contains_key(key) || DETAIL_LIKE_KEYS.contains(&key.as_str()))
}

/// True when `new_data` is the cached `old_data` PLUS late-arriving enrichment
/// keys only (audit finding 5) — the string-based cache-merge guard; the rule
/// itself lives in [`is_detail_extension`]. Both payloads must parse as JSON
/// objects; unparseable input falls through to a plain insert.
fn is_late_detail_extension(old_data: &str, new_data: &str) -> bool {
    let old: Value = match serde_json::from_str(old_data) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let new: Value = match serde_json::from_str(new_data) {
        Ok(v) => v,
        Err(_) => return false,
    };
    is_detail_extension(&old, &new)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Tests: heartbeat merge, queue enqueue/dequeue, meta persistence, purge
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    /// Open a uniquely-named temp DB; returns (db handle, join handle, path).
    fn test_db(name: &str) -> (Db, std::thread::JoinHandle<()>, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "activity-timer-agent-test-{}-{}-{}.db",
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
    async fn heartbeat_merge_extends_last_event_and_queues_raw_rows() {
        let (db, handle, path) = test_db("merge");

        // First event: inserted into cache AND queued.
        let (ins, mer) = db
            .record("aw-watcher-window", vec![ev(1000, 500, r#"{"app":"Chrome","title":"t"}"#)])
            .await
            .unwrap();
        assert_eq!((ins, mer), (1, 0));

        // Same ts + same data, longer duration → merged, duration extended.
        let (ins, mer) = db
            .record("aw-watcher-window", vec![ev(1000, 2500, r#"{"app":"Chrome","title":"t"}"#)])
            .await
            .unwrap();
        assert_eq!((ins, mer), (0, 1));

        // Same ts + same data, SHORTER duration → merged but duration keeps max.
        let (ins, mer) = db
            .record("aw-watcher-window", vec![ev(1000, 100, r#"{"app":"Chrome","title":"t"}"#)])
            .await
            .unwrap();
        assert_eq!((ins, mer), (0, 1));

        let last = db.last_event("aw-watcher-window").unwrap().unwrap();
        assert_eq!(last.timestamp_ms, 1000);
        assert_eq!(last.duration_ms, 2500);

        // Cache holds ONE merged row; the queue holds ALL THREE raw rows.
        let cached = db.all_events_in_range(0, 10_000).unwrap();
        assert_eq!(cached.len(), 1);
        assert_eq!(db.queue_count(), 3);

        // Different data at same ts → new cache row inserted (queue grows too).
        let (ins, mer) = db
            .record("aw-watcher-window", vec![ev(1000, 300, r#"{"app":"Firefox","title":"t"}"#)])
            .await
            .unwrap();
        assert_eq!((ins, mer), (1, 0));
        assert_eq!(db.queue_count(), 4);

        drop(db);
        let _ = handle.join();
        remove_db_files(&path);
    }

    #[test]
    fn late_detail_extension_detection() {
        // Old data + detail/detail_kind → a late-detail arrival.
        assert!(is_late_detail_extension(
            r#"{"site":"YouTube","url":"https://youtube.com/watch?v=x"}"#,
            r#"{"detail":"LTT","detail_kind":"channel","site":"YouTube","url":"https://youtube.com/watch?v=x"}"#,
        ));
        // detail only → also an arrival.
        assert!(is_late_detail_extension(r#"{"a":1}"#, r#"{"a":1,"detail":"x"}"#));
        // browser arriving late merges too — mirrors the server's DETAIL_LIKE_KEYS
        // (detail/detail_kind/browser), so both sides collapse to ONE row.
        assert!(is_late_detail_extension(r#"{"a":1}"#, r#"{"a":1,"browser":"Chrome"}"#));
        assert!(is_late_detail_extension(
            r#"{"url":"https://youtube.com/watch?v=x","site":"YouTube"}"#,
            r#"{"browser":"Librewolf","detail":"LTT","detail_kind":"channel","site":"YouTube","url":"https://youtube.com/watch?v=x"}"#,
        ));
        // Exact duplicate (no new keys) → false; the string-equality path merges it.
        assert!(!is_late_detail_extension(r#"{"a":1}"#, r#"{"a":1}"#));
        // Extra key that is NOT an enrichment key → false.
        assert!(!is_late_detail_extension(r#"{"a":1}"#, r#"{"a":1,"note":"x"}"#));
        // An existing value changed → false (not a late-detail arrival).
        assert!(!is_late_detail_extension(r#"{"a":1}"#, r#"{"a":2,"detail":"x"}"#));
        // Fewer keys → false.
        assert!(!is_late_detail_extension(r#"{"a":1,"b":2}"#, r#"{"a":1}"#));
        // Non-object / unparseable payloads → false.
        assert!(!is_late_detail_extension("not-json", r#"{"detail":"x"}"#));
        assert!(!is_late_detail_extension(r#"{"a":1}"#, "[1,2]"));
    }

    #[tokio::test]
    async fn late_detail_arrival_merges_instead_of_duplicating() {
        // Audit finding 5: a detail arrival for an already-cached event (same ts,
        // data = old + detail/detail_kind) must MERGE into the existing row —
        // richer data wins, duration extends to max — not insert a duplicate.
        let (db, handle, path) = test_db("latedetail");

        // Base web event cached first (no detail yet).
        let base = r#"{"site":"YouTube","url":"https://www.youtube.com/watch?v=x"}"#;
        let (ins, mer) = db.record("aw-watcher-web", vec![ev(1_000, 500, base)]).await.unwrap();
        assert_eq!((ins, mer), (1, 0));

        // Late detail arrival: SAME ts, richer data → merged.
        let richer = r#"{"detail":"LTT","detail_kind":"channel","site":"YouTube","url":"https://www.youtube.com/watch?v=x"}"#;
        let (ins, mer) = db.record("aw-watcher-web", vec![ev(1_000, 900, richer)]).await.unwrap();
        assert_eq!((ins, mer), (0, 1));

        // A repeat of the enriched payload is an exact-string merge as before.
        let (ins, mer) = db.record("aw-watcher-web", vec![ev(1_000, 300, richer)]).await.unwrap();
        assert_eq!((ins, mer), (0, 1));

        let last = db.last_event("aw-watcher-web").unwrap().unwrap();
        assert_eq!(last.timestamp_ms, 1_000);
        assert_eq!(last.duration_ms, 900); // max(500, 900, 300)
        assert_eq!(last.data.get("detail").and_then(Value::as_str), Some("LTT"));
        assert_eq!(last.data.get("detail_kind").and_then(Value::as_str), Some("channel"));

        // Cache holds ONE row (no duplicate); the queue keeps all raw rows.
        let cached = db.all_events_in_range(0, 10_000).unwrap();
        assert_eq!(cached.len(), 1);
        assert_eq!(db.queue_count(), 3);

        // Guard: a genuinely different payload at the same ts (changed detail
        // value) still inserts — only pure late-detail arrivals merge.
        let (ins, mer) = db
            .record(
                "aw-watcher-web",
                vec![ev(1_000, 100, r#"{"detail":"other","site":"YouTube","url":"https://www.youtube.com/watch?v=x"}"#)],
            )
            .await
            .unwrap();
        assert_eq!((ins, mer), (1, 0));

        drop(db);
        let _ = handle.join();
        remove_db_files(&path);
    }

    #[test]
    fn canonical_data_normalizes_key_order() {
        // Sorted-key normalization: same payload in different key order →
        // identical canonical string.
        assert_eq!(
            canonical_data(r#"{"b":2,"a":1}"#),
            canonical_data(r#"{"a":1,"b":2}"#),
        );
        assert_eq!(canonical_data(r#"{"b":2,"a":1}"#), r#"{"a":1,"b":2}"#);
        // Nested objects normalize too.
        assert_eq!(
            canonical_data(r#"{"x":{"p":1,"q":2},"y":3}"#),
            canonical_data(r#"{"y":3,"x":{"q":2,"p":1}}"#),
        );
        // Verbatim payloads are unchanged in content (just re-serialized).
        assert_eq!(canonical_data(r#"{"a":1}"#), r#"{"a":1}"#);
        // Unparseable payloads fall back to the raw string.
        assert_eq!(canonical_data("not-json"), "not-json");
        // Different payloads stay different.
        assert_ne!(canonical_data(r#"{"a":1}"#), canonical_data(r#"{"a":2}"#));
    }

    #[tokio::test]
    async fn exact_heartbeat_with_reordered_keys_merges() {
        // The intermittent-loss hardening: a heartbeat re-emit whose JSON keys
        // arrive in a DIFFERENT order than the stored row must still MERGE
        // (canonical comparison) — the old raw-string equality inserted a
        // duplicate and could shadow the stored detail on /current.
        let (db, handle, path) = test_db("reorderheartbeat");

        let (ins, mer) = db
            .record("aw-watcher-web", vec![ev(1_000, 500, r#"{"url":"https://youtube.com/watch?v=x","browser":"Librewolf","domain":"youtube.com","site":"YouTube"}"#)])
            .await
            .unwrap();
        assert_eq!((ins, mer), (1, 0));

        // Same payload, keys REVERSED, longer duration → merged (not inserted).
        let (ins, mer) = db
            .record("aw-watcher-web", vec![ev(1_000, 800, r#"{"site":"YouTube","domain":"youtube.com","browser":"Librewolf","url":"https://youtube.com/watch?v=x"}"#)])
            .await
            .unwrap();
        assert_eq!((ins, mer), (0, 1), "reordered identical payload must merge");

        let cached = db.all_events_in_range(0, 10_000).unwrap();
        assert_eq!(cached.len(), 1, "no duplicate row from a reordered heartbeat");
        assert_eq!(cached[0].duration_ms, 800);

        drop(db);
        let _ = handle.join();
        remove_db_files(&path);
    }

    #[tokio::test]
    async fn late_detail_with_reordered_keys_merges() {
        // Late-detail arrival whose keys arrive in a different order than the
        // stored row → still merges into the existing row (map-based check).
        let (db, handle, path) = test_db("reorderdetail");

        let base = r#"{"url":"https://www.youtube.com/watch?v=x","browser":"Librewolf","domain":"youtube.com","site":"YouTube"}"#;
        db.record("aw-watcher-web", vec![ev(1_000, 500, base)]).await.unwrap();

        // Re-emit with detail, keys in yet another order.
        let richer = r#"{"detail_kind":"channel","domain":"youtube.com","detail":"LTT","browser":"Librewolf","site":"YouTube","url":"https://www.youtube.com/watch?v=x"}"#;
        let (ins, mer) = db.record("aw-watcher-web", vec![ev(1_000, 900, richer)]).await.unwrap();
        assert_eq!((ins, mer), (0, 1), "reordered late-detail arrival must merge");

        let cached = db.all_events_in_range(0, 10_000).unwrap();
        assert_eq!(cached.len(), 1);
        assert_eq!(cached[0].duration_ms, 900);
        assert_eq!(cached[0].data.get("detail").and_then(Value::as_str), Some("LTT"));
        assert_eq!(cached[0].data.get("detail_kind").and_then(Value::as_str), Some("channel"));

        drop(db);
        let _ = handle.join();
        remove_db_files(&path);
    }

    /// CONCURRENT MULTI-TAB web events: the extension emits web events for
    /// multiple concurrently-active tabs (focused + audible/playing), each with
    /// its own url/title/detail. Two tabs opening at the SAME timestamp own
    /// separate cache rows; each tab's heartbeat merges into ITS OWN row even
    /// though another tab's row shares the timestamp (the old "last row" merge
    /// inserted a duplicate there); a late-detail arrival merges per tab. No
    /// cross-tab collapse anywhere.
    #[tokio::test]
    async fn concurrent_tab_rows_stay_separate_and_merge_per_tab() {
        let (db, handle, path) = test_db("concurrenttabs");

        const TAB_A: &str = r#"{"browser":"Librewolf","domain":"twitter.com","site":"X","title":"Home","url":"https://twitter.com/home"}"#;
        const TAB_B: &str = r#"{"browser":"Librewolf","domain":"youtube.com","site":"YouTube","title":"vid","url":"https://www.youtube.com/watch?v=x"}"#;
        const TAB_B_RICH: &str = r#"{"browser":"Librewolf","detail":"LTT","detail_kind":"channel","domain":"youtube.com","site":"YouTube","title":"vid","url":"https://www.youtube.com/watch?v=x"}"#;

        // Both tabs open at the SAME ts → two separate cache rows.
        let (ins, mer) = db
            .record("aw-watcher-web", vec![ev(1_000, 500, TAB_A), ev(1_000, 500, TAB_B)])
            .await
            .unwrap();
        assert_eq!((ins, mer), (2, 0));

        // Tab A heartbeat (same ts, same data, longer duration) → merges into
        // TAB A's OWN row — even though TAB B's row is the bucket's last row at
        // that ts (the old last-row merge would have inserted a duplicate).
        let (ins, mer) = db.record("aw-watcher-web", vec![ev(1_000, 2_500, TAB_A)]).await.unwrap();
        assert_eq!((ins, mer), (0, 1), "heartbeat merges into its own tab's row");

        let cached = db.all_events_in_range(0, 10_000).unwrap();
        assert_eq!(cached.len(), 2, "two concurrent tabs = two rows, no cross-tab collapse");
        let a = cached
            .iter()
            .find(|r| r.data.get("url").and_then(Value::as_str) == Some("https://twitter.com/home"))
            .expect("tab A row");
        assert_eq!(a.duration_ms, 2_500, "tab A duration extended to max");

        // Tab B late-detail arrival (same ts, TAB B data + detail keys) →
        // merges into TAB B's row only (richer data wins), never into tab A's.
        let (ins, mer) = db.record("aw-watcher-web", vec![ev(1_000, 3_000, TAB_B_RICH)]).await.unwrap();
        assert_eq!((ins, mer), (0, 1), "late detail merges into its own tab's row");

        let cached = db.all_events_in_range(0, 10_000).unwrap();
        assert_eq!(cached.len(), 2, "still exactly two rows — per-tab, no duplicates");
        let b = cached
            .iter()
            .find(|r| r.data.get("detail").and_then(Value::as_str) == Some("LTT"))
            .expect("tab B row with detail");
        assert_eq!(b.duration_ms, 3_000, "tab B duration extended to max");
        assert_eq!(b.data.get("detail_kind").and_then(Value::as_str), Some("channel"));

        // The forward queue carries EVERY raw row (the relay collapses
        // same-tab repeats on ship; the server re-merges on its side).
        assert_eq!(db.queue_count(), 4);

        drop(db);
        let _ = handle.join();
        remove_db_files(&path);
    }

    /// Out-of-order concurrent tabs: a heartbeat for tab A arriving AFTER tab
    /// B's row was inserted still merges into tab A's own row (exact-ts
    /// candidates, not "stream last row" — the server's §20.1 S4 rule).
    #[tokio::test]
    async fn concurrent_tab_heartbeat_out_of_order_merges_own_row() {
        let (db, handle, path) = test_db("concurrenttabs-ooo");

        const TAB_A: &str = r#"{"domain":"twitter.com","site":"X","url":"https://twitter.com/home"}"#;
        const TAB_B: &str = r#"{"domain":"github.com","site":"GitHub","url":"https://github.com/x"}"#;

        // Tab A opens at ts=1_000 …
        db.record("aw-watcher-web", vec![ev(1_000, 500, TAB_A)]).await.unwrap();
        // … then tab B opens at ts=2_000 (later ts, queued/ingested between
        // heartbeats so ordering can't be assumed).
        db.record("aw-watcher-web", vec![ev(2_000, 500, TAB_B)]).await.unwrap();

        // Tab A heartbeat at ts=1_000 (EARLIER than the newest row) → must
        // merge into tab A's row, not insert a duplicate at ts=1_000.
        let (ins, mer) = db.record("aw-watcher-web", vec![ev(1_000, 900, TAB_A)]).await.unwrap();
        assert_eq!((ins, mer), (0, 1));

        let cached = db.all_events_in_range(0, 10_000).unwrap();
        assert_eq!(cached.len(), 2, "two tabs = two rows");
        let a = cached
            .iter()
            .find(|r| r.data.get("url").and_then(Value::as_str) == Some("https://twitter.com/home"))
            .expect("tab A row");
        assert_eq!(a.duration_ms, 900);

        drop(db);
        let _ = handle.join();
        remove_db_files(&path);
    }

    #[tokio::test]
    async fn late_detail_merges_when_stored_row_already_has_browser() {
        // The stored row ALREADY carries `browser` (and the agent-side
        // enrichment keys): a re-emit that adds detail/detail_kind on top must
        // merge regardless — the enrichment keys already present never block
        // the late-detail merge.
        let (db, handle, path) = test_db("browserpresent");

        let stored = r#"{"browser":"Librewolf","domain":"youtube.com","site":"YouTube","url":"https://www.youtube.com/watch?v=x"}"#;
        db.record("aw-watcher-web", vec![ev(1_000, 500, stored)]).await.unwrap();

        // Browser unchanged; detail/detail_kind added (different key order).
        let richer = r#"{"url":"https://www.youtube.com/watch?v=x","detail":"LTT","browser":"Librewolf","detail_kind":"channel","site":"YouTube","domain":"youtube.com"}"#;
        let (ins, mer) = db.record("aw-watcher-web", vec![ev(1_000, 1_200, richer)]).await.unwrap();
        assert_eq!((ins, mer), (0, 1), "stored browser must not block the late-detail merge");

        let cached = db.all_events_in_range(0, 10_000).unwrap();
        assert_eq!(cached.len(), 1);
        assert_eq!(cached[0].duration_ms, 1_200);
        assert_eq!(cached[0].data.get("browser").and_then(Value::as_str), Some("Librewolf"));
        assert_eq!(cached[0].data.get("detail").and_then(Value::as_str), Some("LTT"));

        // A changed browser VALUE is still not a late-detail arrival → insert.
        let (ins, mer) = db
            .record(
                "aw-watcher-web",
                vec![ev(1_000, 100, r#"{"browser":"Chrome","domain":"youtube.com","site":"YouTube","url":"https://www.youtube.com/watch?v=x","detail":"LTT","detail_kind":"channel"}"#)],
            )
            .await
            .unwrap();
        assert_eq!((ins, mer), (1, 0));

        drop(db);
        let _ = handle.join();
        remove_db_files(&path);
    }

    #[tokio::test]
    async fn late_detail_merge_leaves_richer_row_in_queue() {
        // The relay ships from the queue, so after a late-detail merge the
        // queue must carry the detail-bearing data — not only the pre-detail
        // snapshot (`relay::merge_batch` collapses the pair, richer wins; this
        // pins the queue side of that contract).
        let (db, handle, path) = test_db("queuedetail");

        let base = r#"{"site":"YouTube","url":"https://www.youtube.com/watch?v=x"}"#;
        db.record("aw-watcher-web", vec![ev(1_000, 500, base)]).await.unwrap();
        let rich = r#"{"detail":"LTT","detail_kind":"channel","site":"YouTube","url":"https://www.youtube.com/watch?v=x"}"#;
        let (ins, mer) = db.record("aw-watcher-web", vec![ev(1_000, 900, rich)]).await.unwrap();
        assert_eq!((ins, mer), (0, 1));

        // Cache: ONE richer row. Queue: both raw rows …
        let cached = db.all_events_in_range(0, 10_000).unwrap();
        assert_eq!(cached.len(), 1);
        assert_eq!(cached[0].duration_ms, 900);
        assert_eq!(cached[0].data.get("detail").and_then(Value::as_str), Some("LTT"));
        let peeked = db.peek_queue(10).unwrap();
        assert_eq!(peeked.len(), 2);

        // … and the detail-bearing re-emit is among them.
        let has_detail = peeked.iter().any(|r| {
            serde_json::from_str::<Value>(&r.data)
                .map(|v| v.get("detail").and_then(Value::as_str) == Some("LTT"))
                .unwrap_or(false)
        });
        assert!(has_detail, "queue must carry the detail-bearing re-emit");

        drop(db);
        let _ = handle.join();
        remove_db_files(&path);
    }

    #[tokio::test]
    async fn queue_enqueue_dequeue_roundtrip() {
        let (db, handle, path) = test_db("queue");

        db.record(
            "aw-watcher-web",
            vec![ev(100, 50, r#"{"url":"https://a.com"}"#), ev(200, 60, r#"{"url":"https://b.com"}"#)],
        )
        .await
        .unwrap();
        assert_eq!(db.queue_count(), 2);

        // Peek returns oldest-first with ids; rows stay until confirmed deleted.
        let peeked = db.peek_queue(10).unwrap();
        assert_eq!(peeked.len(), 2);
        assert_eq!(peeked[0].bucket, "aw-watcher-web");
        assert_eq!(peeked[0].timestamp_ms, 100);
        assert_eq!(db.queue_count(), 2); // peek does not dequeue

        let deleted = db.queue_delete(vec![peeked[0].id]).await.unwrap();
        assert_eq!(deleted, 1);
        assert_eq!(db.queue_count(), 1);

        let rest = db.peek_queue(10).unwrap();
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].timestamp_ms, 200);

        drop(db);
        let _ = handle.join();
        remove_db_files(&path);
    }

    #[tokio::test]
    async fn meta_persistence_roundtrip() {
        let (db, handle, path) = test_db("meta");

        assert!(db.get_meta("device_id").unwrap().is_none());
        db.set_meta("device_id", "dev-abc123").await.unwrap();
        assert_eq!(db.get_meta("device_id").unwrap().as_deref(), Some("dev-abc123"));

        // Overwrite (upsert) works.
        db.set_meta("device_id", "dev-xyz789").await.unwrap();
        assert_eq!(db.get_meta("device_id").unwrap().as_deref(), Some("dev-xyz789"));

        drop(db);
        let _ = handle.join();
        remove_db_files(&path);
    }

    #[tokio::test]
    async fn last_activity_end_ms_is_the_max_event_end() {
        // §21.2 startup-gap source: MAX(timestamp_ms + duration_ms) across all
        // buckets; an open (duration-0) row contributes its start.
        let (db, handle, path) = test_db("lastactivity");

        // Empty cache → None (nothing to reconcile on a first run).
        assert_eq!(db.last_activity_end_ms().unwrap(), None);

        db.record("aw-watcher-window", vec![ev(1_000, 500, r#"{"app":"Word"}"#)]).await.unwrap();
        db.record("aw-watcher-afk", vec![ev(2_000, 0, r#"{"status":"not-idle"}"#)]).await.unwrap();
        db.record("aw-watcher-web", vec![ev(500, 1_000, r#"{"url":"https://x.com"}"#)]).await.unwrap();
        // Ends: window 1_500, afk 2_000 (open), web 1_500 → max 2_000.
        assert_eq!(db.last_activity_end_ms().unwrap(), Some(2_000));

        drop(db);
        let _ = handle.join();
        remove_db_files(&path);
    }

    #[tokio::test]
    async fn last_activity_end_ms_considers_forward_queue_after_ring_purge() {
        // §21.2 robustness: the events ring is purged but the forward queue is
        // NOT — last_activity_end_ms must still report the queued last activity
        // so startup gap detection survives a long offline period.
        let (db, handle, path) = test_db("lastactivityqueue");

        db.record("aw-watcher-afk", vec![ev(10_000, 5_000, r#"{"status":"not-idle"}"#)]).await.unwrap();
        assert_eq!(db.last_activity_end_ms().unwrap(), Some(15_000));

        // Purge the whole ring (cutoff above every event); queue untouched.
        let purged = db.purge(20_000).await.unwrap();
        assert_eq!(purged, 1);
        assert!(db.last_event("aw-watcher-afk").unwrap().is_none(), "ring is empty");
        // … but the queued event still anchors gap detection.
        assert_eq!(db.last_activity_end_ms().unwrap(), Some(15_000), "queue must still anchor the last activity");

        drop(db);
        let _ = handle.join();
        remove_db_files(&path);
    }

    #[tokio::test]
    async fn import_legacy_data_copies_meta_queue_and_events() {
        // §21.7: a legacy agent.db (from an unwritable data dir) is imported
        // into a fresh DB — meta (device_id), forward queue, and cache ring all
        // survive so nothing is lost on the fallback.
        let legacy_path = std::env::temp_dir().join(format!(
            "activity-timer-agent-import-legacy-{}-{}.db",
            std::process::id(),
            now_ms()
        ));
        remove_db_files(&legacy_path);

        // Build the legacy DB: device_id meta + one window event + one afk event.
        {
            let (legacy, legacy_handle) = Db::open(&legacy_path).expect("open legacy db");
            legacy.set_meta("device_id", "dev-legacy-123").await.unwrap();
            legacy.set_meta("extension_seen", "1").await.unwrap();
            legacy
                .record(
                    "aw-watcher-window",
                    vec![ev(1_000, 2_000, r#"{"app":"Word","title":"doc","exe":"winword.exe"}"#)],
                )
                .await
                .unwrap();
            legacy
                .record(
                    "aw-watcher-afk",
                    vec![ev(5_000, 0, r#"{"status":"not-idle"}"#)],
                )
                .await
                .unwrap();
            legacy.sync().await.unwrap();
            drop(legacy);
            let _ = legacy_handle.join();
        }

        // Fresh target DB → import.
        let (db, handle, path) = test_db("importtarget");
        let stats = db.import_legacy_data(&legacy_path).await.expect("import should succeed");
        assert_eq!(stats.meta, 2, "device_id + extension_seen");
        assert_eq!(stats.queued, 2, "window + afk queue rows");
        assert_eq!(stats.events, 2, "window + afk cache rows");

        // device_id meta survived (so resolve_auto_device_id reuses it).
        assert_eq!(db.get_meta("device_id").unwrap().as_deref(), Some("dev-legacy-123"));
        // Queue + cache ring survived.
        assert_eq!(db.queue_count(), 2);
        assert_eq!(db.last_event("aw-watcher-window").unwrap().map(|r| r.duration_ms), Some(2_000));
        // Gap detection sees the imported last activity (afk open at 5_000).
        assert_eq!(db.last_activity_end_ms().unwrap(), Some(5_000));

        drop(db);
        let _ = handle.join();
        remove_db_files(&path);
        remove_db_files(&legacy_path);
    }

    #[tokio::test]
    async fn import_legacy_data_missing_file_is_a_clean_error() {
        // A non-existent legacy DB returns an error (the caller treats it as
        // non-fatal and runs fresh) — it must NOT panic or corrupt the target.
        let (db, handle, path) = test_db("importmissing");
        let missing = std::env::temp_dir().join("activity-timer-agent-import-does-not-exist.db");
        let err = db.import_legacy_data(&missing).await.expect_err("missing legacy db must error");
        assert!(err.contains("not found"), "unexpected error: {err}");
        // Target DB is still healthy.
        assert_eq!(db.queue_count(), 0);
        drop(db);
        let _ = handle.join();
        remove_db_files(&path);
    }

    #[tokio::test]
    async fn purge_only_touches_cache_ring_not_queue() {
        let (db, handle, path) = test_db("purge");

        db.record(
            "aw-watcher-afk",
            vec![ev(1_000, 500, r#"{"status":"idle"}"#), ev(9_000, 500, r#"{"status":"not-idle"}"#)],
        )
        .await
        .unwrap();

        // Purge cutoff above the first event removes it from the cache only.
        let purged = db.purge(5_000).await.unwrap();
        assert_eq!(purged, 1);

        let remaining = db.all_events_in_range(0, 100_000).unwrap();
        assert_eq!(remaining.len(), 1);
        // Queue untouched — offline events must survive retention purges.
        assert_eq!(db.queue_count(), 2);

        drop(db);
        let _ = handle.join();
        remove_db_files(&path);
    }

    #[tokio::test]
    async fn sync_makes_fire_forget_rows_visible_immediately() {
        let (db, handle, path) = test_db("sync");

        // Fire-and-forget rows are buffered; without a flush they stay invisible.
        assert!(db.record_fire_forget("aw-watcher-window", ev(10, 5, r#"{"app":"A"}"#)));
        assert!(db.record_fire_forget("aw-watcher-window", ev(20, 5, r#"{"app":"B"}"#)));

        // sync() forces the buffered ops to commit — visible right away, no
        // waiting for the 2 s flush window.
        db.sync().await.unwrap();
        assert_eq!(db.queue_count(), 2);
        let peeked = db.peek_queue(10).unwrap();
        assert_eq!(peeked.len(), 2);

        drop(db);
        let _ = handle.join();
        remove_db_files(&path);
    }

    #[tokio::test]
    async fn fire_forget_record_works() {
        let (db, handle, path) = test_db("ff");
        assert!(db.record_fire_forget("aw-watcher-window", ev(10, 5, r#"{"app":"A"}"#)));
        // Give the writer thread a moment to flush (cadence is 2 s).
        tokio::time::sleep(Duration::from_millis(3_500)).await;
        assert_eq!(db.queue_count(), 1);
        let last = db.last_event("aw-watcher-window").unwrap();
        assert!(last.is_some());

        drop(db);
        let _ = handle.join();
        remove_db_files(&path);
    }
}