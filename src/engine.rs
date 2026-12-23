//! Sessions and statement execution (tcop/postgres.c, commands/*, executor
//! entry points for DML).

use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Weak};

use crate::storage::rmlock::{RmLock, RmReadGuard, RmWriteGuard};
use std::time::{Duration, Instant};

use crate::ast::*;
use crate::deparse::{expr_to_sql, quote_ident};
use crate::error::{PgError, Result, RETRY_CODE, WAIT_CODE};
use crate::executor::{Env, Executor};
use crate::parser::{parse_sql, Parser};
use crate::plan::{BExpr, ColInfo, Plan, Row, Scope};
use crate::planner::{PlannedQuery, Planner};
use crate::storage::catalog::{Column, Oid, TableDef};
use crate::storage::mvcc::TxStatus;
use crate::storage::blob::BlobStore;
use crate::storage::{read_only_error, ReplicaUpdate, Rewrite, Storage, Transaction};
use crate::types::{DataType, Value};

#[derive(Debug, Clone)]
pub struct QueryResult {
    /// Some(..) for statements that return rows.
    pub columns: Option<Vec<(String, DataType)>>,
    pub rows: Vec<Row>,
    pub tag: String,
}

impl QueryResult {
    fn command(tag: impl Into<String>) -> Self {
        QueryResult { columns: None, rows: vec![], tag: tag.into() }
    }
}

pub struct Engine {
    storage: RmLock<Storage>,
    me: Weak<Engine>,
    /// A thread is following the store as a replica.
    following: AtomicBool,
    /// How often a replica polls the store for new WAL.
    poll_interval: Duration,
    /// Serializes `refresh`: applying row changes under shared access
    /// relies on one thread at a time doing it.
    refreshing: std::sync::Mutex<()>,
    /// Lets a due checkpoint start under a steady stream of transactions
    /// (see `MaintenanceGate`).
    gate: std::sync::Mutex<MaintenanceGate>,
    gate_open: std::sync::Condvar,
}

/// A checkpoint (or vacuum) needs a moment with no transaction running.
/// Under steady load there may never be one: transactions overlap, so the
/// WAL grows without bound, and with it the time a new replica or a new
/// primary spends replaying it, which is what scaling out in an instant
/// depends on. (With 8 sessions committing as fast as a 20 ms store
/// allows, a 40 s run saw no checkpoint, against more than 2 due.)
///
/// So once one is due while transactions run, new transactions wait at
/// `begin` for the running ones to end (usually one commit, tens of ms);
/// the last to end runs the checkpoint and reopens the gate. If they do not
/// end within `DRAIN_MAX` (a session idle in a transaction, a long report),
/// the gate opens anyway and is not closed again for a while (doubling up
/// to a minute), so such a session costs others at most a short pause now
/// and then, never a stall.
#[derive(Default)]
struct MaintenanceGate {
    closed_at: Option<Instant>,
    /// Do not close again before this (after a drain that timed out, or a
    /// checkpoint that failed).
    quiet_until: Option<Instant>,
    backoff: Duration,
}

const DRAIN_MAX: Duration = Duration::from_millis(500);
const DRAIN_BACKOFF: Duration = Duration::from_secs(5);
const DRAIN_BACKOFF_MAX: Duration = Duration::from_secs(60);

impl MaintenanceGate {
    fn back_off(&mut self) {
        self.backoff = if self.backoff.is_zero() { DRAIN_BACKOFF } else { (self.backoff * 2).min(DRAIN_BACKOFF_MAX) };
        self.quiet_until = Some(Instant::now() + self.backoff);
        self.closed_at = None;
    }
}

/// Default interval at which replicas poll the object store.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(1000);

impl Engine {
    fn wrap(st: Storage, poll_interval: Duration) -> Arc<Engine> {
        Arc::new_cyclic(|me| Engine {
            storage: RmLock::new(st),
            me: me.clone(),
            following: AtomicBool::new(false),
            poll_interval,
            refreshing: std::sync::Mutex::new(()),
            gate: std::sync::Mutex::new(MaintenanceGate::default()),
            gate_open: std::sync::Condvar::new(),
        })
    }

    pub fn in_memory() -> Arc<Engine> {
        Engine::wrap(Storage::in_memory(), DEFAULT_POLL_INTERVAL)
    }

    /// Open a local data directory.
    pub fn open(dir: &std::path::Path) -> Result<Arc<Engine>> {
        Ok(Engine::wrap(Storage::open(dir)?, DEFAULT_POLL_INTERVAL))
    }

    /// Open a store as the primary (the server that accepts writes).
    pub fn open_store(store: Arc<dyn BlobStore>) -> Result<Arc<Engine>> {
        Ok(Engine::wrap(Storage::open_store(store)?, DEFAULT_POLL_INTERVAL))
    }

    /// Open a store as a read-only replica. With `poll`, a background thread
    /// keeps it up to date; without, call `refresh`.
    pub fn open_replica(store: Arc<dyn BlobStore>, poll: Option<Duration>) -> Result<Arc<Engine>> {
        let e = Engine::wrap(Storage::open_replica(store)?, poll.unwrap_or(DEFAULT_POLL_INTERVAL));
        if poll.is_some() {
            e.start_following();
        }
        Ok(e)
    }

    /// Exclusive access (DDL, checkpoints, replica reloads and replicated DDL).
    pub fn lock(&self) -> RmWriteGuard<'_, Storage> {
        self.storage.write()
    }

    /// The storage's writer epoch, read without a lock: plans made at an
    /// older epoch are stale (see `CachedPlan`).
    pub fn write_epoch_hint(&self) -> u64 {
        self.storage.epoch_hint()
    }

    /// Shared access: queries and INSERT/UPDATE/DELETE run in parallel and
    /// lock the tables they use (`Storage::lock_tables`); transactions
    /// begin and end under shared access too.
    pub fn read(&self) -> RmReadGuard<'_, Storage> {
        self.storage.read()
    }

    pub fn begin(&self) -> Transaction {
        self.pass_gate();
        self.read().begin()
    }

    /// Wait while a due checkpoint drains the running transactions.
    fn pass_gate(&self) {
        let mut g = self.gate.lock().unwrap_or_else(|p| p.into_inner());
        while let Some(closed) = g.closed_at {
            let waited = closed.elapsed();
            if waited >= DRAIN_MAX {
                g.back_off();
                self.gate_open.notify_all();
                break;
            }
            g = self.gate_open.wait_timeout(g, DRAIN_MAX - waited).unwrap_or_else(|p| p.into_inner()).0;
        }
    }

    /// Roll back `tx`. Transactions that changed the catalog need exclusive
    /// access; the others only lock the tables they changed.
    pub fn abort(&self, tx: Transaction) {
        if Storage::has_catalog_undo(&tx) {
            self.lock().abort(tx);
        } else {
            let st = self.read();
            st.abort_tuples(tx);
            self.after_xact_end(st);
        }
    }

    /// Run a due checkpoint or vacuum (needs exclusive access), or, if
    /// transactions are running, hold new ones back until they end.
    fn after_xact_end(&self, st: RmReadGuard<'_, Storage>) {
        if !st.maintenance_due() {
            return;
        }
        if st.no_active_xacts() {
            drop(st);
            let mut st = self.lock();
            st.maintenance();
            let done = !st.maintenance_due();
            drop(st);
            let mut g = self.gate.lock().unwrap_or_else(|p| p.into_inner());
            if done {
                g.backoff = Duration::ZERO;
                g.closed_at = None;
            } else if g.closed_at.is_some() {
                // it failed (or a transaction slipped in): do not keep
                // holding everyone back for it
                g.back_off();
            }
            self.gate_open.notify_all();
        } else if !st.is_read_only() {
            drop(st);
            let mut g = self.gate.lock().unwrap_or_else(|p| p.into_inner());
            if g.closed_at.is_none() && g.quiet_until.is_none_or(|t| Instant::now() >= t) {
                g.closed_at = Some(Instant::now());
            }
        }
    }

    /// Replicas, and primaries that another server superseded, refuse writes.
    pub fn is_read_only(&self) -> bool {
        self.read().is_read_only()
    }

    /// Commit `tx`, flushing its WAL record without holding any lock so
    /// that concurrent commits can share one fsync.
    pub fn commit(&self, mut tx: Transaction) -> Result<()> {
        let mut result = Ok(());
        let st = self.read();
        match st.commit_start(&mut tx) {
            Err(e) => {
                drop(st);
                self.abort(tx);
                return Err(e);
            }
            Ok(Some((f, seq))) => {
                drop(st);
                let r = f.flush_upto(seq);
                match r {
                    Err(e) => {
                        self.abort(tx);
                        result = Err(e);
                    }
                    Ok(()) => self.read().commit_finish(tx),
                }
            }
            Ok(None) => {
                st.commit_finish(tx);
                drop(st);
            }
        }
        let st = self.read();
        if st.is_fenced() {
            drop(st);
            let mut st = self.lock();
            if st.is_fenced() {
                // Another server took over: stop writing, follow it instead.
                eprintln!("pgrs: another server became the primary; continuing as a read-only replica");
                st.demote();
                drop(st);
                self.start_following();
            }
        } else {
            self.after_xact_end(st);
        }
        result
    }

    /// Write a checkpoint (used at shutdown). Returns
    /// once its cleanup is done too, but runs that without holding the
    /// storage, so other sessions go on meanwhile.
    pub fn checkpoint(&self) -> Result<()> {
        let pending = self.read().take_cleanups();
        for h in pending {
            let _ = h.join();
        }
        let cleanup = self.lock().checkpoint_deferred()?;
        if let Some(c) = cleanup {
            c.run();
        }
        Ok(())
    }

    /// Replica: apply what the primary wrote since the last call.
    /// Returns whether anything changed.
    pub fn refresh(&self) -> Result<bool> {
        let _one_at_a_time = self.refreshing.lock().unwrap_or_else(|p| p.into_inner());
        let Some(pos) = self.read().replica_position() else {
            return Ok(false);
        };
        // network I/O happens without the lock; only applying takes it
        match Storage::fetch_replica_update(&pos)? {
            ReplicaUpdate::None => Ok(false),
            ReplicaUpdate::Apply { records, generation, checkpoint } => {
                // Row changes (nearly every poll) lock only the tables they
                // change, so queries on the replica do not wait for them;
                // DDL takes the storage exclusively.
                let applied = if Storage::changes_rows_only(&records) {
                    self.read().apply_replica_rows(&records, generation, checkpoint.as_deref())
                } else {
                    self.lock().apply_replica_update(&records, generation, checkpoint.as_deref())
                };
                if applied {
                    return Ok(true);
                }
                // not where the primary was: start over from the checkpoint
                let fresh = Storage::reload_replica(pos.store().clone())?;
                self.replace_storage(fresh);
                Ok(true)
            }
            ReplicaUpdate::Reload(fresh) => {
                self.replace_storage(*fresh);
                Ok(true)
            }
        }
    }

    /// Switch to a freshly loaded copy of the database. The old copy is
    /// freed after the lock is released: dropping millions of rows takes
    /// long enough to stall every query if done under it.
    fn replace_storage(&self, fresh: Storage) {
        let old = std::mem::replace(&mut *self.lock(), fresh);
        drop(old);
    }

    fn start_following(&self) {
        if self.following.swap(true, AtomicOrdering::SeqCst) {
            return;
        }
        let me = self.me.clone();
        let interval = self.poll_interval;
        std::thread::spawn(move || {
            let mut last_error: Option<String> = None;
            loop {
                std::thread::sleep(interval);
                let Some(engine) = me.upgrade() else { break };
                match engine.refresh() {
                    Ok(_) => last_error = None,
                    Err(e) => {
                        // report each distinct problem once
                        if last_error.as_deref() != Some(e.message.as_str()) {
                            eprintln!("pgrs: replica could not catch up: {}", e.message);
                            last_error = Some(e.message.clone());
                        }
                    }
                }
            }
        });
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TxState {
    Idle,
    InBlock,
    Failed,
}

pub struct Session {
    engine: Arc<Engine>,
    tx: Option<Transaction>,
    in_block: bool,
    failed: bool,
    settings: BTreeMap<String, String>,
    /// NOTICE/WARNING messages produced by the last statement.
    pub notices: Vec<(String, String)>,
    /// Last value returned by nextval() per sequence in this session.
    currvals: std::collections::HashMap<String, i64>,
    /// Open savepoints of the current transaction block.
    savepoints: Vec<(String, (usize, usize))>,
    /// COPY ... FROM STDIN waiting for its data.
    pending_copy: Option<Box<crate::ast::CopyStmt>>,
    /// Statements and SELECT plans of query strings this session ran,
    /// keyed by the query text (see `SqlCache`).
    sql_cache: SqlCache,
}

/// A SELECT's plan, kept to run the same query string again without
/// parsing and planning it (together most of a primary-key lookup's CPU:
/// 3.7 µs + 4 µs of 9 µs). Valid while no writer has taken the storage
/// exclusively since it was made (`epoch`): every catalog change (DDL,
/// replicated DDL, a replica reload) does, so a plan never outlives the
/// tables, columns and indexes it was made for. Plans that hold
/// per-execution state or depend on the current data are not kept
/// (`Planner::reusable`).
struct CachedPlan {
    epoch: u64,
    nparams: usize,
    pq: PlannedQuery,
    tables: Vec<Oid>,
    /// A query shape's plan (see `ShapeEntry`): the parameters are the
    /// constants taken out of the text, with these types.
    lifted: Option<Rc<[DataType]>>,
}

type PlanSlot = Option<Rc<CachedPlan>>;

struct CachedSql {
    stmts: Vec<Arc<Statement>>,
    plans: Vec<PlanSlot>,
    /// Used since the cache last made room (second-chance eviction).
    hit: bool,
}

/// Per-session cache of parsed statements and plans by query text. When a
/// load spike multiplies the query rate, the same few statements (an ORM's
/// or a driver's parameterized queries, prepared or sent unnamed each
/// time) make up nearly all of it; serving them from here cuts the CPU per
/// query to the execution itself, so each server handles several times
/// the rate. Per session, so lookups take no lock and sessions never
/// contend for it.
/// A query shape (`crate::shape`) seen often enough to keep.
enum ShapeEntry {
    /// Queries of this shape run this statement (the query with its
    /// constants as parameters `$1`, `$2`, ...) and plan.
    Ready { stmt: Arc<Statement>, plan: Rc<CachedPlan>, hit: bool },
    /// Its plan with parameters would not be the plan the query's own text
    /// gets (or it is not a plain SELECT): planned from the text each time.
    /// Checked again after the catalog changes.
    Unusable { epoch: u64, hit: bool },
}

#[derive(Default)]
struct SqlCache {
    map: HashMap<String, CachedSql, std::hash::BuildHasherDefault<TextHasher>>,
    /// Query shapes by key (`Shape::key`), for clients that write their
    /// values into the SQL text: their strings differ every time, so `map`
    /// never hits, but they come in a few shapes.
    shapes: HashMap<String, ShapeEntry, std::hash::BuildHasherDefault<TextHasher>>,
    /// Queries run by their shape (for tests and diagnostics).
    shape_runs: u64,
    /// Hashes of query strings seen once recently. A string is kept only
    /// when it comes again soon (within about as many distinct strings as
    /// the cache holds): a client that writes its values into the SQL text
    /// sends a new string nearly every time, and keeping those would cost
    /// more (allocating, evicting and freeing them) than it could save.
    seen: std::collections::HashSet<u64, std::hash::BuildHasherDefault<crate::plan::IntHasher>>,
}

/// Word-at-a-time hash for query strings (SipHash costs more than the
/// lookup is worth here; the cache is per session, so a client can only
/// ever collide its own entries).
#[derive(Default)]
struct TextHasher(u64);

impl std::hash::Hasher for TextHasher {
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        let mut chunks = bytes.chunks_exact(8);
        for c in &mut chunks {
            h = (h.rotate_left(5) ^ u64::from_le_bytes(c.try_into().unwrap())).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
        }
        for &b in chunks.remainder() {
            h = (h.rotate_left(5) ^ b as u64).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
        }
        self.0 = h;
    }
    fn finish(&self) -> u64 {
        self.0 ^ (self.0 >> 32)
    }
}

// SAFETY: the only non-Send parts are the `Rc<CachedPlan>` handles. Every
// clone of one is made and dropped within a single `Session` method call
// (`select_plan` hands one to its caller, which drops it before returning),
// so all handles to a plan always belong to the one session and move
// between threads together with it; none is ever used from two threads.
unsafe impl Send for SqlCache {}

/// Longer query strings (bulk INSERTs with literal rows) are not kept.
const SQL_CACHE_MAX_LEN: usize = 4096;
/// Entries per session. When full, the entries not used since the cache
/// last made room are dropped (all of them if every one was used).
const SQL_CACHE_MAX_ENTRIES: usize = 256;
/// Strings seen once that are remembered (as hashes) at a time.
const SQL_CACHE_MAX_SEEN: usize = 512;

impl SqlCache {
    /// The parsed statements of `sql` and their plan slots (to be given
    /// back with `put_plans`). `keep` admits the string at once instead of
    /// on its second use (a named prepared statement says it will be run
    /// again).
    fn statements(&mut self, sql: &str, keep: bool) -> Result<(Vec<Arc<Statement>>, Vec<PlanSlot>)> {
        if let Some(c) = self.map.get_mut(sql) {
            c.hit = true;
            let mut plans = std::mem::take(&mut c.plans);
            if plans.len() != c.stmts.len() {
                plans = vec![None; c.stmts.len()];
            }
            return Ok((c.stmts.clone(), plans));
        }
        let stmts: Vec<Arc<Statement>> = parse_sql(sql)?.into_iter().map(Arc::new).collect();
        let plans = vec![None; stmts.len()];
        if sql.len() <= SQL_CACHE_MAX_LEN && (keep || self.seen_before(sql)) {
            if self.map.len() >= SQL_CACHE_MAX_ENTRIES {
                self.map.retain(|_, c| std::mem::take(&mut c.hit));
                if self.map.len() >= SQL_CACHE_MAX_ENTRIES {
                    self.map.clear();
                }
            }
            self.map.insert(sql.to_string(), CachedSql { stmts: stmts.clone(), plans: Vec::new(), hit: false });
        }
        Ok((stmts, plans))
    }

    /// Make room for one more shape (as `statements` does for strings).
    fn shape_room(&mut self) {
        if self.shapes.len() >= SQL_CACHE_MAX_ENTRIES {
            self.shapes.retain(|_, e| match e {
                ShapeEntry::Ready { hit, .. } | ShapeEntry::Unusable { hit, .. } => std::mem::take(hit),
            });
            if self.shapes.len() >= SQL_CACHE_MAX_ENTRIES {
                self.shapes.clear();
            }
        }
    }

    fn seen_before(&mut self, sql: &str) -> bool {
        use std::hash::BuildHasher;
        let h = self.map.hasher().hash_one(sql);
        if self.seen.remove(&h) {
            return true;
        }
        if self.seen.len() >= SQL_CACHE_MAX_SEEN {
            self.seen.clear();
        }
        self.seen.insert(h);
        false
    }

    /// Give back the plan slots taken by `statements` (none kept is the
    /// same as giving back nothing).
    fn put_plans(&mut self, sql: &str, plans: Vec<PlanSlot>) {
        if plans.iter().all(|p| p.is_none()) {
            return;
        }
        if let Some(c) = self.map.get_mut(sql) {
            if c.plans.is_empty() && plans.len() == c.stmts.len() {
                c.plans = plans;
            }
        }
    }
}

/// Describe result: parameter types and output columns.
pub type Description = (Vec<DataType>, Option<Vec<(String, DataType)>>);

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            self.engine.abort(tx);
        }
    }
}

fn default_settings() -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    for (k, v) in [
        ("server_version", "16.0"),
        ("server_version_num", "160000"),
        ("server_encoding", "UTF8"),
        ("client_encoding", "UTF8"),
        ("datestyle", "ISO, MDY"),
        ("timezone", "UTC"),
        ("standard_conforming_strings", "on"),
        ("integer_datetimes", "on"),
        ("transaction_isolation", "read committed"),
        ("default_transaction_isolation", "read committed"),
        ("search_path", "\"$user\", public"),
        ("application_name", ""),
        ("extra_float_digits", "1"),
        ("max_identifier_length", "63"),
        ("is_superuser", "on"),
        ("lc_collate", "C"),
        ("statement_timeout", "0"),
    ] {
        m.insert(k.to_string(), v.to_string());
    }
    m
}

impl Session {
    pub fn new(engine: Arc<Engine>) -> Session {
        let mut s = Session { engine, tx: None, in_block: false, failed: false, settings: default_settings(), notices: Vec::new(), currvals: Default::default(), savepoints: Vec::new(), pending_copy: None, sql_cache: SqlCache::default() };
        s.sync_role_settings();
        s
    }

    /// Settings that say whether this server accepts writes. Clients use
    /// them to find the primary (libpq's target_session_attrs=read-write
    /// reads in_hot_standby / default_transaction_read_only, or runs
    /// SHOW transaction_read_only).
    fn sync_role_settings(&mut self) {
        let on = if self.engine.is_read_only() { "on" } else { "off" };
        for k in ["transaction_read_only", "default_transaction_read_only", "in_hot_standby"] {
            self.settings.insert(k.to_string(), on.to_string());
        }
    }

    /// How many queries this session ran from a kept query shape (their
    /// constants as parameters of a plan made once) instead of planning
    /// their text.
    pub fn shape_runs(&self) -> u64 {
        self.sql_cache.shape_runs
    }

    pub fn tx_state(&self) -> TxState {
        if self.failed {
            TxState::Failed
        } else if self.in_block {
            TxState::InBlock
        } else {
            TxState::Idle
        }
    }

    pub fn setting(&self, name: &str) -> Option<&str> {
        self.settings.get(&name.to_lowercase()).map(|s| s.as_str())
    }

    pub fn set_setting(&mut self, name: &str, value: &str) {
        self.settings.insert(name.to_lowercase(), value.to_string());
    }

    /// Execute a simple-query string. Stops at the first error.
    pub fn execute(&mut self, sql: &str) -> Vec<Result<QueryResult>> {
        // a string not kept as it is may still have a known shape
        let mut shape = None;
        if sql.len() <= SQL_CACHE_MAX_LEN && !self.sql_cache.map.contains_key(sql) {
            if let Some(sh) = crate::shape::shape(sql) {
                match self.run_shape(sh) {
                    Ok(r) => return vec![r],
                    Err(sh) => shape = Some(sh),
                }
            }
        }
        let out = self.execute_text(sql);
        if let Some(sh) = shape {
            if out.len() == 1 && out[0].is_ok() {
                self.note_shape(sh, sql);
            }
        }
        out
    }

    /// Run a query by its shape, if the shape is kept and its plan is
    /// current; otherwise give the shape back.
    fn run_shape(&mut self, sh: crate::shape::Shape) -> std::result::Result<Result<QueryResult>, crate::shape::Shape> {
        let epoch = self.engine.write_epoch_hint();
        let (stmt, plan) = match self.sql_cache.shapes.get_mut(&sh.key) {
            Some(ShapeEntry::Ready { stmt, plan, hit }) if plan.epoch == epoch => {
                *hit = true;
                (stmt.clone(), plan.clone())
            }
            Some(ShapeEntry::Ready { .. }) => {
                // made before a catalog change: check it again
                self.sql_cache.shapes.remove(&sh.key);
                return Err(sh);
            }
            Some(ShapeEntry::Unusable { hit, .. }) => {
                *hit = true;
                return Err(sh);
            }
            None => return Err(sh),
        };
        let (key, lits, _, _) = sh.into_parts();
        self.sql_cache.shape_runs += 1;
        let params: Vec<Value> = lits.into_iter().map(crate::shape::Lit::into_value).collect();
        let mut slot = Some(plan);
        let r = self.run_statement_with(&stmt, &params, Some(&mut slot));
        if let (Some(new), Some(ShapeEntry::Ready { plan, .. })) = (slot, self.sql_cache.shapes.get_mut(&key)) {
            *plan = new;
        }
        Ok(r)
    }

    /// A query of shape `sh` ran from its text `sql`. Keep the shape when it
    /// comes again soon (as `SqlCache` keeps strings), if planning it with
    /// its constants as parameters gives the same plan as the text: the same
    /// plan nodes and indexes, the same output columns and types, and no
    /// choice made from the constants' values or the current data. Queries
    /// whose constants mean something else as parameters are left alone:
    /// positions (ORDER BY 1) stay in the shape, and a string compared
    /// with a char(n) column (blank-padded, unlike text) is not kept.
    fn note_shape(&mut self, sh: crate::shape::Shape, sql: &str) {
        let check_again = match self.sql_cache.shapes.get(&sh.key) {
            Some(ShapeEntry::Unusable { epoch, .. }) => *epoch != self.engine.write_epoch_hint(),
            Some(ShapeEntry::Ready { .. }) => false,
            None => self.sql_cache.seen_before(&sh.key),
        };
        if !check_again {
            return;
        }
        let (key, lits, toks, semicolon) = sh.into_parts();
        let types: Rc<[DataType]> = lits.iter().map(|l| l.ty()).collect();
        let entry = {
            let st = self.engine.read();
            let epoch = st.write_epoch();
            shape_plan(&st, epoch, sql, toks, semicolon, types).map_or(ShapeEntry::Unusable { epoch, hit: false }, |(stmt, plan)| {
                ShapeEntry::Ready { stmt, plan: Rc::new(plan), hit: false }
            })
        };
        if !self.sql_cache.shapes.contains_key(&key) {
            self.sql_cache.shape_room();
        }
        self.sql_cache.shapes.insert(key, entry);
    }

    fn execute_text(&mut self, sql: &str) -> Vec<Result<QueryResult>> {
        let (stmts, mut plans) = match self.sql_cache.statements(sql, false) {
            Ok(s) => s,
            Err(e) => {
                if self.in_block {
                    self.failed = true;
                }
                return vec![Err(e)];
            }
        };
        // Several statements in one query string run in one implicit transaction.
        let implicit = !self.in_block
            && stmts.len() > 1
            && !stmts.iter().any(|s| matches!(**s, Statement::Begin | Statement::StartTransaction | Statement::BeginIso { .. } | Statement::Commit | Statement::Rollback));
        if implicit {
            let tx = self.engine.begin();
            self.tx = Some(tx);
            self.in_block = true;
        }
        let mut out = Vec::new();
        let mut ok = true;
        for (s, slot) in stmts.iter().zip(plans.iter_mut()) {
            let r = self.run_statement_with(s, &[], Some(slot));
            let err = r.is_err();
            out.push(r);
            if err {
                ok = false;
                break;
            }
        }
        self.sql_cache.put_plans(sql, plans);
        if implicit {
            self.in_block = false;
            self.failed = false;
            self.end_block_state();
            if let Some(tx) = self.tx.take() {
                if ok {
                    if let Err(e) = self.engine.commit(tx) {
                        out.push(Err(e));
                    }
                } else {
                    self.engine.abort(tx);
                }
            }
        }
        out
    }

    /// Columns of the COPY ... FROM STDIN waiting for data, if any.
    pub fn copy_in_columns(&self) -> Option<usize> {
        let c = self.pending_copy.as_ref()?;
        Some(match &c.columns {
            Some(cols) => cols.len(),
            None => self.engine.read().table(&c.table).map(|d| d.columns.len()).unwrap_or(0),
        })
    }

    /// The client aborted the COPY (CopyFail) or the connection ended.
    pub fn abort_copy(&mut self) {
        self.pending_copy = None;
        if self.in_block {
            self.failed = true;
        }
    }

    /// Run COPY ... FROM STDIN with the data the client sent.
    pub fn finish_copy(&mut self, data: &[u8]) -> Result<QueryResult> {
        let c = self.pending_copy.take().ok_or_else(|| PgError::internal("no COPY in progress"))?;
        let r = (|| {
            let text = String::from_utf8(data.to_vec()).map_err(|_| PgError::new("22021", "invalid byte sequence for encoding \"UTF8\""))?;
            let ncols = match &c.columns {
                Some(cols) => cols.len(),
                None => self.engine.read().table(&c.table).map(|d| d.columns.len()).unwrap_or(0),
            };
            let rows = parse_copy_data(&text, &c, ncols)?;
            let n = rows.len();
            if n > 0 {
                use crate::ast::{Expr, Insert, InsertSource};
                let loc = crate::ast::Loc::none();
                let values = rows
                    .into_iter()
                    .map(|r| {
                        r.into_iter()
                            .map(|f| match f {
                                None => Expr::Literal(Value::Null, loc),
                                Some(s) => Expr::Cast { expr: Box::new(Expr::Literal(Value::Text(s), loc)), ty: DataType::Unknown, loc },
                            })
                            .collect()
                    })
                    .collect();
                let ins = Statement::Insert(Insert {
                    table: c.table.clone(),
                    table_loc: loc,
                    columns: c.columns.clone(),
                    column_locs: vec![],
                    source: InsertSource::Values(values),
                    on_conflict_do_nothing: false,
                    returning: vec![],
                });
                self.run_statement(&ins, &[])?;
            }
            Ok(QueryResult::command(format!("COPY {n}")))
        })();
        if r.is_err() && self.in_block {
            self.failed = true;
        }
        r
    }

    fn run_copy(&mut self, c: &crate::ast::CopyStmt) -> Result<QueryResult> {
        if c.from {
            let def = self
                .engine
                .read()
                .table(&c.table)
                .cloned()
                .ok_or_else(|| PgError::new("42P01", format!("relation \"{}\" does not exist", c.table)))?;
            if let Some(cols) = &c.columns {
                for col in cols {
                    if def.column_index(col).is_none() {
                        return Err(PgError::new("42703", format!("column \"{col}\" of relation \"{}\" does not exist", c.table)));
                    }
                }
            }
            let n = c.columns.as_ref().map(|v| v.len()).unwrap_or(def.columns.len());
            self.pending_copy = Some(Box::new(c.clone()));
            let mut cols = vec![("__copy_in__".to_string(), DataType::Text)];
            cols.extend((0..n).map(|_| (String::new(), DataType::Text)));
            return Ok(QueryResult { columns: Some(cols), rows: vec![], tag: String::new() });
        }
        let sel = match &c.query {
            Some(q) => Statement::Select(q.clone()),
            None => {
                let cols = match &c.columns {
                    Some(v) => v.iter().map(|x| format!("\"{}\"", x.replace('"', "\"\""))).collect::<Vec<_>>().join(", "),
                    None => "*".to_string(),
                };
                Session::parse(&format!("select {cols} from \"{}\"", c.table.replace('"', "\"\"")))?
            }
        };
        let res = self.run_statement(&sel, &[])?;
        let cols = res.columns.clone().unwrap_or_default();
        let mut out = Vec::new();
        if c.header {
            let names: Vec<Option<String>> = cols.iter().map(|(n, _)| Some(n.clone())).collect();
            out.push(Value::Text(format_copy_line(&names, c, true)));
        }
        for row in &res.rows {
            let fields: Vec<Option<String>> = row
                .iter()
                .zip(&cols)
                .map(|(v, (_, ty))| if matches!(v, Value::Null) { None } else { Some(v.to_text_typed(*ty)) })
                .collect();
            out.push(Value::Text(format_copy_line(&fields, c, false)));
        }
        let mut header = vec![("__copy_out__".to_string(), DataType::Text)];
        header.extend(cols.iter().map(|(n, _)| (n.clone(), DataType::Text)));
        let n = res.rows.len();
        Ok(QueryResult { columns: Some(header), rows: out.into_iter().map(|v| vec![v]).collect(), tag: format!("COPY {n}") })
    }

    /// Per-block state that ends with COMMIT / ROLLBACK.
    fn end_block_state(&mut self) {
        self.savepoints.clear();
        let d = self.settings.get("default_transaction_isolation").cloned().unwrap_or_else(|| "read committed".into());
        self.settings.insert("transaction_isolation".into(), d);
    }

    /// Execute one parsed statement with parameters.
    pub fn run_statement(&mut self, stmt: &Statement, params: &[Value]) -> Result<QueryResult> {
        self.run_statement_with(stmt, params, None)
    }

    /// Parse a statement for the extended protocol, reusing the parse of an
    /// earlier identical query string (drivers that send every query as an
    /// unnamed Parse repeat the same few strings). `named`: a named
    /// prepared statement, which will be run again, so its plan is kept
    /// from the first execution.
    pub fn prepare(&mut self, sql: &str, named: bool) -> Result<Arc<Statement>> {
        let (stmts, plans) = self.sql_cache.statements(sql, named)?;
        self.sql_cache.put_plans(sql, plans);
        match stmts.len() {
            0 => Ok(Arc::new(Statement::Empty)),
            1 => Ok(stmts.into_iter().next().unwrap()),
            _ => Err(PgError::new("42601", "cannot insert multiple commands into a prepared statement")),
        }
    }

    /// Run a statement made by `prepare(sql)`, reusing its cached plan.
    pub fn run_prepared(&mut self, sql: &str, stmt: &Statement, params: &[Value]) -> Result<QueryResult> {
        let mut plans = self.prepared_plans(sql);
        let r = self.run_statement_with(stmt, params, plans.as_mut().map(|p| &mut p[0]));
        if let Some(p) = plans {
            self.sql_cache.put_plans(sql, p);
        }
        r
    }

    /// Output columns of a statement made by `prepare(sql)` when run with
    /// `nparams` parameters (Describe of a portal). A SELECT is planned as
    /// it will run, and the plan is kept for the Execute that follows.
    pub fn describe_prepared(&mut self, sql: &str, stmt: &Statement, nparams: usize) -> Result<Option<Vec<(String, DataType)>>> {
        let Statement::Select(q) = stmt else {
            return Ok(self.describe(stmt)?.1);
        };
        let mut plans = self.prepared_plans(sql);
        let r = {
            let st = self.engine.read();
            let epoch = st.write_epoch();
            let mut none = None;
            let slot = plans.as_mut().map_or(&mut none, |p| &mut p[0]);
            select_plan(&st, epoch, q, nparams, slot).map(|c| Some(result_columns(&c.pq)))
        };
        if let Some(p) = plans {
            self.sql_cache.put_plans(sql, p);
        }
        r
    }

    fn prepared_plans(&mut self, sql: &str) -> Option<Vec<PlanSlot>> {
        let c = self.sql_cache.map.get_mut(sql)?;
        if c.stmts.len() != 1 {
            return None;
        }
        let p = std::mem::take(&mut c.plans);
        Some(if p.len() == 1 { p } else { vec![None] })
    }

    fn run_statement_with(&mut self, stmt: &Statement, params: &[Value], mut slot: Option<&mut PlanSlot>) -> Result<QueryResult> {
        self.notices.clear();
        match stmt {
            Statement::Begin | Statement::StartTransaction | Statement::BeginIso { .. } => {
                let (start, level) = match stmt {
                    Statement::BeginIso { start, level } => (*start, Some(level.as_str())),
                    Statement::StartTransaction => (true, None),
                    _ => (false, None),
                };
                if self.in_block {
                    self.notices.push(("WARNING".into(), "there is already a transaction in progress".into()));
                } else {
                    let mut tx = self.engine.begin();
                    let lv = level.map(|l| l.to_string()).unwrap_or_else(|| self.settings.get("default_transaction_isolation").cloned().unwrap_or_default());
                    tx.repeatable = lv == "repeatable read" || lv == "serializable";
                    self.settings.insert("transaction_isolation".into(), if lv.is_empty() { "read committed".into() } else { lv });
                    self.tx = Some(tx);
                    self.in_block = true;
                    self.savepoints.clear();
                }
                return Ok(QueryResult::command(if start { "START TRANSACTION" } else { "BEGIN" }));
            }
            Statement::Savepoint(name) => {
                if !self.in_block {
                    return Err(PgError::new("25P01", "SAVEPOINT can only be used in transaction blocks"));
                }
                if self.failed {
                    return Err(PgError::new("25P02", "current transaction is aborted, commands ignored until end of transaction block"));
                }
                let mark = self.engine.lock().savepoint_mark(self.tx.as_ref().unwrap());
                self.savepoints.push((name.clone(), mark));
                return Ok(QueryResult::command("SAVEPOINT"));
            }
            Statement::ReleaseSavepoint(name) | Statement::RollbackTo(name) => {
                if !self.in_block {
                    let what = if matches!(stmt, Statement::RollbackTo(_)) { "ROLLBACK TO SAVEPOINT" } else { "RELEASE SAVEPOINT" };
                    return Err(PgError::new("25P01", format!("{what} can only be used in transaction blocks")));
                }
                let Some(pos) = self.savepoints.iter().rposition(|(n, _)| n == name) else {
                    return Err(PgError::new("3B001", format!("savepoint \"{name}\" does not exist")));
                };
                if matches!(stmt, Statement::RollbackTo(_)) {
                    let mark = self.savepoints[pos].1;
                    self.savepoints.truncate(pos + 1);
                    let mut tx = self.tx.take().unwrap();
                    self.engine.lock().rollback_to_mark(&mut tx, mark);
                    self.tx = Some(tx);
                    self.failed = false;
                    return Ok(QueryResult::command("ROLLBACK"));
                }
                self.savepoints.truncate(pos);
                return Ok(QueryResult::command("RELEASE"));
            }
            Statement::SetTransaction { level } => {
                if !self.in_block {
                    self.notices.push(("WARNING".into(), "SET TRANSACTION can only be used in transaction blocks".into()));
                    return Ok(QueryResult::command("SET"));
                }
                if self.failed {
                    return Err(PgError::new("25P02", "current transaction is aborted, commands ignored until end of transaction block"));
                }
                let tx = self.tx.as_mut().unwrap();
                if tx.iso_snap.is_some() || tx.wrote || tx.cid > 0 {
                    return Err(PgError::new("25001", "SET TRANSACTION ISOLATION LEVEL must be called before any query"));
                }
                tx.repeatable = level == "repeatable read" || level == "serializable";
                self.settings.insert("transaction_isolation".into(), level.clone());
                return Ok(QueryResult::command("SET"));
            }
            Statement::Commit | Statement::Rollback => {
                let is_commit = matches!(stmt, Statement::Commit);
                if !self.in_block {
                    self.notices.push(("WARNING".into(), "there is no transaction in progress".into()));
                    return Ok(QueryResult::command(if is_commit { "COMMIT" } else { "ROLLBACK" }));
                }
                let failed = self.failed;
                self.in_block = false;
                self.failed = false;
                self.end_block_state();
                let tx = self.tx.take().unwrap();
                if is_commit && !failed {
                    self.engine.commit(tx)?;
                    return Ok(QueryResult::command("COMMIT"));
                }
                self.engine.abort(tx);
                return Ok(QueryResult::command("ROLLBACK"));
            }
            _ => {}
        }
        if self.failed {
            return Err(PgError::new(
                "25P02",
                "current transaction is aborted, commands ignored until end of transaction block",
            ));
        }
        match stmt {
            Statement::Copy(c) => {
                let r = self.run_copy(c);
                if r.is_err() && self.in_block {
                    self.failed = true;
                }
                return r;
            }
            Statement::Empty => return Ok(QueryResult::command("")),
            Statement::Set { name, value } => {
                let v = value.trim_matches('\'').to_string();
                let name = name.to_lowercase();
                if name == "transaction_isolation" || name == "default_transaction_isolation" {
                    let lv = v.to_lowercase();
                    if !matches!(lv.as_str(), "read committed" | "read uncommitted" | "repeatable read" | "serializable" | "default") {
                        return Err(PgError::new("22023", format!("invalid value for parameter \"{name}\": \"{v}\"")));
                    }
                    let lv = if lv == "default" || lv == "read uncommitted" { "read committed".to_string() } else { lv };
                    if name == "default_transaction_isolation" {
                        self.settings.insert(name, lv);
                    } else if let Some(tx) = self.tx.as_mut().filter(|_| self.in_block) {
                        tx.repeatable = lv == "repeatable read" || lv == "serializable";
                        self.settings.insert(name, lv);
                    }
                    return Ok(QueryResult::command("SET"));
                }
                self.settings.insert(name, if v.eq_ignore_ascii_case("default") { String::new() } else { v });
                return Ok(QueryResult::command("SET"));
            }
            Statement::Show { name } => {
                self.sync_role_settings();
                let key = name.to_lowercase();
                if key == "all" {
                    let rows = self.settings.iter().map(|(k, v)| vec![Value::Text(k.clone()), Value::Text(v.clone())]).collect();
                    return Ok(QueryResult {
                        columns: Some(vec![("name".into(), DataType::Text), ("setting".into(), DataType::Text)]),
                        rows,
                        tag: "SHOW".into(),
                    });
                }
                let v = self
                    .settings
                    .get(&key)
                    .ok_or_else(|| PgError::new("42704", format!("unrecognized configuration parameter \"{name}\"")))?;
                return Ok(QueryResult {
                    columns: Some(vec![(guc_display_name(&key), DataType::Text)]),
                    rows: vec![vec![Value::Text(v.clone())]],
                    tag: "SHOW".into(),
                });
            }
            _ => {}
        }

        let autocommit = !self.in_block;
        if autocommit {
            if let Statement::Select(q) = stmt {
                if q.lock {
                    // row locks need a real transaction
                } else if let Some(r) = self.read_only_select(q, params, slot.as_deref_mut()) {
                    return r;
                }
            }
            self.tx = Some(self.engine.begin());
        }
        let mut tx = self.tx.take().unwrap();
        tx.currvals = std::mem::take(&mut self.currvals);
        let r = self.exec_with_retry(&mut tx, stmt, params, slot);
        self.currvals = std::mem::take(&mut tx.currvals);
        if autocommit {
            match r {
                Ok(res) => {
                    self.engine.commit(tx)?;
                    Ok(res)
                }
                Err(e) => {
                    self.engine.abort(tx);
                    Err(e)
                }
            }
        } else {
            if r.is_err() {
                self.failed = true;
            }
            self.tx = Some(tx);
            r
        }
    }

    /// An autocommit SELECT runs under the shared lock with a virtual
    /// transaction (no xid, nothing to commit), like PostgreSQL's read-only
    /// transactions. Returns None if it has to be re-run the normal way.
    fn read_only_select(&mut self, q: &crate::ast::Query, params: &[Value], slot: Option<&mut PlanSlot>) -> Option<Result<QueryResult>> {
        let mut tx = Transaction::virtual_tx();
        tx.currvals = std::mem::take(&mut self.currvals);
        let r = {
            let st = self.engine.read();
            let epoch = st.write_epoch();
            exec_select(&st, &mut tx, q, params, slot.map(|s| (s, epoch)))
        };
        self.currvals = std::mem::take(&mut tx.currvals);
        if let Err(e) = &r {
            if e.code == WAIT_CODE || e.code == RETRY_CODE {
                return None;
            }
        }
        if !tx.touched_sequences.is_empty() {
            // nextval()/setval() ran: log the new sequence state durably
            let mut st = self.engine.lock();
            let mut real = st.begin();
            real.touched_sequences = std::mem::take(&mut tx.touched_sequences);
            if let Err(e) = st.commit(real) {
                return Some(Err(e));
            }
        }
        Some(r)
    }

    fn exec_with_retry(&mut self, tx: &mut Transaction, stmt: &Statement, params: &[Value], mut slot: Option<&mut PlanSlot>) -> Result<QueryResult> {
        let start = Instant::now();
        // Queries and row changes share the storage and lock only their
        // tables; everything else (DDL) takes the storage exclusively.
        let shared = matches!(
            stmt,
            Statement::Select(_) | Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::Explain(_)
        );
        loop {
            let mut notices = Vec::new();
            let r = if shared {
                let st = self.engine.read();
                st.start_statement(tx);
                if tx.repeatable && tx.iso_snap.is_none() {
                    st.fix_isolation_snapshot(tx);
                }
                let epoch = st.write_epoch();
                let r = exec_statement_shared(&st, tx, stmt, params, slot.as_deref_mut().map(|s| (s, epoch)));
                if matches!(&r, Err(e) if e.code == WAIT_CODE || e.code == RETRY_CODE) {
                    st.undo_statement(tx);
                }
                r
            } else {
                let mut st = self.engine.lock();
                st.start_statement(tx);
                if tx.repeatable && tx.iso_snap.is_none() {
                    st.fix_isolation_snapshot(tx);
                }
                let r = exec_statement(&mut st, tx, stmt, params, &mut notices);
                if matches!(&r, Err(e) if e.code == WAIT_CODE || e.code == RETRY_CODE) {
                    st.undo_statement_exclusive(tx);
                }
                r
            };
            match r {
                Err(e) if e.code == WAIT_CODE => {
                    let other: u64 = e.message.parse().unwrap_or(0);
                    self.engine.read().set_waiting(tx.xid, other)?;
                    // Wait (outside the lock) until the other transaction ends.
                    let mut sleep = Duration::from_micros(50);
                    loop {
                        std::thread::sleep(sleep);
                        sleep = (sleep * 2).min(Duration::from_millis(10));
                        let st = self.engine.read();
                        if st.xact_status(other) != TxStatus::InProgress {
                            break;
                        }
                        if start.elapsed() > Duration::from_secs(60) {
                            st.clear_waiting(tx.xid);
                            return Err(PgError::new("55P03", "lock timeout: waited too long for a concurrent transaction"));
                        }
                    }
                    self.engine.read().clear_waiting(tx.xid);
                    continue;
                }
                Err(e) if e.code == RETRY_CODE => continue,
                r => {
                    tx.cid += 1;
                    self.notices.extend(notices);
                    return r;
                }
            }
        }
    }

    /// Plan a statement without executing it (extended protocol Describe).
    pub fn describe(&mut self, stmt: &Statement) -> Result<Description> {
        let st = self.engine.read();
        describe_statement(&st, stmt)
    }

    pub fn parse(sql: &str) -> Result<Statement> {
        let mut v = parse_sql(sql)?;
        match v.len() {
            0 => Ok(Statement::Empty),
            1 => Ok(v.remove(0)),
            _ => Err(PgError::new("42601", "cannot insert multiple commands into a prepared statement")),
        }
    }
}

fn describe_statement(st: &Storage, stmt: &Statement) -> Result<Description> {
    let mut p = Planner::new(st);
    match stmt {
        Statement::Select(q) => {
            let pq = p.plan_query(q)?;
            Ok((p.param_types.clone(), Some(pq.cols.iter().map(|c| (c.name.clone(), c.ty)).collect())))
        }
        Statement::Insert(Insert { table, returning, .. })
        | Statement::Update(Update { table, returning, .. })
        | Statement::Delete(Delete { table, returning, .. }) => {
            let def = p.table_def(table)?.clone();
            let cols = if returning.is_empty() {
                None
            } else {
                let scope = table_scope(&def, table);
                p.push_scope(scope);
                let r = bind_returning(&mut p, returning);
                p.pop_scope();
                let (_, cols) = r?;
                Some(cols)
            };
            Ok((vec![], cols))
        }
        Statement::Show { name } => Ok((vec![], Some(vec![(guc_display_name(&name.to_lowercase()), DataType::Text)]))),
        Statement::Explain(_) => Ok((vec![], Some(vec![("QUERY PLAN".into(), DataType::Text)]))),
        _ => Ok((vec![], None)),
    }
}

fn table_scope(def: &TableDef, alias: &str) -> Scope {
    Scope::new(def.columns.iter().map(|c| ColInfo::new(Some(alias.to_string()), c.name.clone(), c.ty)).collect())
}

fn bind_returning(p: &mut Planner, items: &[SelectItem]) -> Result<(Vec<BExpr>, Vec<(String, DataType)>)> {
    let mut exprs = Vec::new();
    let mut cols = Vec::new();
    for it in items {
        match it {
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                // all table columns (scope is the table)
                let names: Vec<(String, Option<String>)> = Vec::new();
                let _ = names;
                return Err(PgError::internal("wildcard must be expanded before binding"));
            }
            SelectItem::Expr { expr, alias } => {
                let (b, t) = p.bind_expr(expr)?;
                exprs.push(b);
                cols.push((alias.clone().unwrap_or_else(|| expr.default_name()), if t == DataType::Unknown { DataType::Text } else { t }));
            }
        }
    }
    Ok((exprs, cols))
}

/// Expand `*` in RETURNING lists into explicit columns.
fn expand_returning(items: &[SelectItem], def: &TableDef, alias: &str) -> Vec<SelectItem> {
    let mut out = Vec::new();
    for it in items {
        match it {
            SelectItem::Wildcard => {
                for c in &def.columns {
                    out.push(SelectItem::Expr { expr: Expr::Column { table: Some(alias.to_string()), name: c.name.clone(), loc: Loc::none() }, alias: Some(c.name.clone()) });
                }
            }
            SelectItem::QualifiedWildcard(t) if t == alias => {
                for c in &def.columns {
                    out.push(SelectItem::Expr { expr: Expr::Column { table: Some(alias.to_string()), name: c.name.clone(), loc: Loc::none() }, alias: Some(c.name.clone()) });
                }
            }
            other => out.push(other.clone()),
        }
    }
    out
}

fn notice(n: &mut Vec<(String, String)>, msg: String) {
    n.push(("NOTICE".into(), msg));
}

/// Execute one statement inside a transaction while holding the storage lock.
/// SELECT ... FOR UPDATE: lock the rows the (single-table) query reads.
fn lock_selected_rows(st: &Storage, tx: &mut Transaction, q: &crate::ast::Query, params: &[Value]) -> Result<()> {
    use crate::ast::{SetExpr, TableRef};
    let unsupported = || PgError::new("0A000", "FOR UPDATE is only supported for queries on a single table");
    let SetExpr::Select(sel) = &q.body else { return Err(unsupported()) };
    let [TableRef::Table { name, alias, .. }] = sel.from.as_slice() else { return Err(unsupported()) };
    if !sel.group_by.is_empty() || sel.having.is_some() || !matches!(sel.distinct, crate::ast::Distinct::None) {
        return Err(PgError::new("0A000", "FOR UPDATE is not allowed with GROUP BY, HAVING or DISTINCT"));
    }
    let def = st.table(name).cloned().ok_or_else(|| PgError::new("42P01", format!("relation \"{name}\" does not exist")))?;
    let (plan, tables) = {
        let mut p = Planner::new(st);
        p.param_types = vec![DataType::Unknown; params.len()];
        let plan = p.plan_modify_scan(name, alias.as_deref(), &[], sel.selection.as_ref())?.0;
        (plan, p.used_tables())
    };
    let locks = st.lock_tables(&tables, &[def.oid]);
    let mut ex = Executor::new(st, tx, params);
    let rows = ex.exec(&plan, None)?;
    drop(ex);
    let ncols = def.columns.len();
    for row in &rows {
        let tid = row[ncols].as_i64().unwrap() as u64;
        st.lock_row(&locks, tx, def.oid, tid)?;
    }
    Ok(())
}

fn format_copy_line(fields: &[Option<String>], c: &crate::ast::CopyStmt, header: bool) -> String {
    let mut line = String::new();
    for (i, f) in fields.iter().enumerate() {
        if i > 0 {
            line.push(c.delimiter);
        }
        match f {
            None => line.push_str(&c.null),
            Some(s) if c.csv => {
                let need = s.is_empty() && c.null.is_empty() && !header
                    || s.contains(c.delimiter)
                    || s.contains(c.quote)
                    || s.contains('\n')
                    || s.contains('\r')
                    || (!c.null.is_empty() && *s == c.null);
                if need {
                    line.push(c.quote);
                    for ch in s.chars() {
                        if ch == c.quote {
                            line.push(c.quote);
                        }
                        line.push(ch);
                    }
                    line.push(c.quote);
                } else {
                    line.push_str(s);
                }
            }
            Some(s) => {
                for ch in s.chars() {
                    match ch {
                        '\\' => line.push_str("\\\\"),
                        '\n' => line.push_str("\\n"),
                        '\r' => line.push_str("\\r"),
                        '\t' => line.push_str("\\t"),
                        c2 => line.push(c2),
                    }
                }
            }
        }
    }
    line.push('\n');
    line
}

/// Split COPY data into rows of fields (None = NULL).
fn parse_copy_data(text: &str, c: &crate::ast::CopyStmt, ncols: usize) -> Result<Vec<Vec<Option<String>>>> {
    let mut rows: Vec<Vec<Option<String>>> = Vec::new();
    if c.csv {
        // character state machine: quoted fields may span lines
        let chars: Vec<char> = text.chars().collect();
        let mut i = 0;
        let mut row: Vec<Option<String>> = Vec::new();
        let mut field = String::new();
        let mut quoted = false;
        let mut any = false;
        let mut finish_field = |row: &mut Vec<Option<String>>, field: &mut String, quoted: &mut bool| {
            let f = std::mem::take(field);
            row.push(if !*quoted && f == c.null { None } else { Some(f) });
            *quoted = false;
        };
        while i < chars.len() {
            let ch = chars[i];
            any = true;
            if ch == c.quote {
                quoted = true;
                i += 1;
                while i < chars.len() {
                    if chars[i] == c.quote {
                        if i + 1 < chars.len() && chars[i + 1] == c.quote {
                            field.push(c.quote);
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    field.push(chars[i]);
                    i += 1;
                }
                continue;
            }
            if ch == c.delimiter {
                finish_field(&mut row, &mut field, &mut quoted);
            } else if ch == '\n' || ch == '\r' {
                if ch == '\r' && chars.get(i + 1) == Some(&'\n') {
                    i += 1;
                }
                finish_field(&mut row, &mut field, &mut quoted);
                if !(row.len() == 1 && row[0].as_deref() == Some("\\.")) {
                    rows.push(std::mem::take(&mut row));
                } else {
                    row.clear();
                    any = false;
                    break;
                }
                any = false;
            } else {
                field.push(ch);
            }
            i += 1;
        }
        if any {
            finish_field(&mut row, &mut field, &mut quoted);
            rows.push(row);
        }
        if c.header && !rows.is_empty() {
            rows.remove(0);
        }
    } else {
        let mut first = true;
        for line in text.split('\n') {
            let line = line.strip_suffix('\r').unwrap_or(line);
            if line == "\\." {
                break;
            }
            if first {
                first = false;
                if c.header {
                    continue;
                }
            }
            if line.is_empty() && ncols != 1 {
                continue;
            }
            let mut row = Vec::new();
            let mut field = String::new();
            let mut raw = String::new();
            let mut it = line.chars().peekable();
            loop {
                match it.next() {
                    Some(ch) if ch == c.delimiter => {
                        row.push(if raw == c.null { None } else { Some(std::mem::take(&mut field)) });
                        field.clear();
                        raw.clear();
                    }
                    Some('\\') => {
                        raw.push('\\');
                        match it.next() {
                            Some(e) => {
                                raw.push(e);
                                field.push(match e {
                                    'n' => '\n',
                                    't' => '\t',
                                    'r' => '\r',
                                    'b' => '\u{8}',
                                    'f' => '\u{c}',
                                    'v' => '\u{b}',
                                    o => o,
                                });
                            }
                            None => field.push('\\'),
                        }
                    }
                    Some(ch) => {
                        raw.push(ch);
                        field.push(ch);
                    }
                    None => {
                        row.push(if raw == c.null { None } else { Some(field) });
                        break;
                    }
                }
            }
            rows.push(row);
        }
        // a trailing newline leaves one empty line
        if ncols == 1 {
            while rows.last().is_some_and(|r| r.len() == 1 && r[0].as_deref() == Some("")) && text.ends_with('\n') {
                rows.pop();
                break;
            }
        }
    }
    for r in &rows {
        if r.len() < ncols {
            return Err(PgError::new("22P04", "missing data for column"));
        }
        if r.len() > ncols {
            return Err(PgError::new("22P04", "extra data after last expected column"));
        }
    }
    Ok(rows)
}

/// The plan of a SELECT run with `nparams` parameters: the one in `slot`
/// if it is still valid at `epoch`, or a new one (kept in `slot` when it
/// may be reused).
fn select_plan(st: &Storage, epoch: u64, q: &crate::ast::Query, nparams: usize, slot: &mut PlanSlot) -> Result<Rc<CachedPlan>> {
    if let Some(c) = slot.as_ref().filter(|c| c.epoch == epoch && c.nparams == nparams) {
        return Ok(c.clone());
    }
    // a shape's plan made stale by a catalog change after the session
    // looked at it: plan again with the same parameter types
    let lifted = slot.as_ref().and_then(|c| c.lifted.clone()).filter(|t| t.len() == nparams);
    let mut p = Planner::new(st);
    match &lifted {
        Some(types) => {
            p.param_types = types.to_vec();
            p.lifted = true;
        }
        None => p.param_types = vec![DataType::Unknown; nparams],
    }
    let pq = p.plan_query(q)?;
    let c = Rc::new(CachedPlan { epoch, nparams, pq, tables: p.used_tables(), lifted });
    *slot = if p.reusable() { Some(c.clone()) } else { None };
    Ok(c)
}

/// The statement and plan for a query shape (see `Session::note_shape`),
/// or None if they would not be the query's own.
fn shape_plan(
    st: &Storage,
    epoch: u64,
    sql: &str,
    toks: Vec<(crate::lexer::Token, usize)>,
    semicolon: bool,
    types: Rc<[DataType]>,
) -> Option<(Arc<Statement>, CachedPlan)> {
    let Ok(Statement::Select(q)) = crate::shape::Shape::parse(toks, semicolon) else { return None };
    if q.lock {
        return None;
    }
    let orig = parse_sql(sql).ok()?;
    let [Statement::Select(oq)] = orig.as_slice() else { return None };
    let mut po = Planner::new(st);
    let opq = po.plan_query(oq).ok()?;
    let mut p = Planner::new(st);
    p.param_types = types.to_vec();
    p.lifted = true;
    let pq = p.plan_query(&q).ok()?;
    if !po.reusable() || !p.reusable() || p.param_types[..] != types[..] || result_columns(&opq) != result_columns(&pq) {
        return None;
    }
    let (mut a, mut b) = (Vec::new(), Vec::new());
    opq.plan.explain(&mut a, 0);
    pq.plan.explain(&mut b, 0);
    if a != b {
        return None;
    }
    let tables = p.used_tables();
    let padded = tables.iter().any(|oid| st.rel(*oid).is_ok_and(|r| r.def.columns.iter().any(|c| matches!(c.ty, DataType::Char(_)))));
    if padded {
        return None;
    }
    let plan = CachedPlan { epoch, nparams: types.len(), pq, tables, lifted: Some(types) };
    Some((Arc::new(Statement::Select(q)), plan))
}

fn result_columns(pq: &PlannedQuery) -> Vec<(String, DataType)> {
    pq.cols.iter().map(|c| (c.name.clone(), c.ty)).collect()
}

fn exec_select(st: &Storage, tx: &mut Transaction, q: &crate::ast::Query, params: &[Value], cache: Option<(&mut PlanSlot, u64)>) -> Result<QueryResult> {
    let mut none = None;
    let (slot, epoch) = cache.unwrap_or((&mut none, 0));
    let c = select_plan(st, epoch, q, params.len(), slot)?;
    let _locks = st.lock_tables(&c.tables, &[]);
    let mut ex = Executor::new(st, tx, params);
    let rows = ex.exec(&c.pq.plan, None)?;
    let n = rows.len();
    Ok(QueryResult { columns: Some(result_columns(&c.pq)), rows, tag: format!("SELECT {n}") })
}

fn exec_statement(
    st: &mut Storage,
    tx: &mut Transaction,
    stmt: &Statement,
    params: &[Value],
    notices: &mut Vec<(String, String)>,
) -> Result<QueryResult> {
    if st.is_read_only() {
        if let Some(cmd) = write_command(stmt) {
            return Err(read_only_error(cmd));
        }
    }
    match stmt {
        Statement::Select(_) | Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::Explain(_) => {
            exec_statement_shared(st, tx, stmt, params, None)
        }
        Statement::CreateTable(ct) => exec_create_table(st, tx, ct, params, notices),
        Statement::DropTable { names, if_exists } => {
            for n in names {
                match st.table_oid(n) {
                    Some(oid) => st.drop_table(tx, oid)?,
                    None if *if_exists => notice(notices, format!("table \"{n}\" does not exist, skipping")),
                    None => return Err(PgError::new("42P01", format!("table \"{n}\" does not exist"))),
                }
            }
            Ok(QueryResult::command("DROP TABLE"))
        }
        Statement::CreateIndex(ci) => exec_create_index(st, tx, ci, notices),
        Statement::DropIndex { names, if_exists } => {
            for n in names {
                let found = st
                    .table_names()
                    .into_iter()
                    .filter_map(|t| st.table(&t).cloned())
                    .find(|d| d.indexes.iter().any(|i| &i.name == n));
                match found {
                    Some(mut def) => {
                        let idx = def.indexes.iter().position(|i| &i.name == n).unwrap();
                        if def.indexes[idx].constraint {
                            return Err(PgError::new(
                                "2BP01",
                                format!("cannot drop index {n} because constraint {n} on table {} requires it", def.name),
                            )
                            .with_hint(format!("You can drop constraint {n} on table {} instead.", def.name)));
                        }
                        def.indexes.remove(idx);
                        st.alter_table(tx, def, Rewrite::None)?;
                    }
                    None if *if_exists => notice(notices, format!("index \"{n}\" does not exist, skipping")),
                    None => return Err(PgError::new("42704", format!("index \"{n}\" does not exist"))),
                }
            }
            Ok(QueryResult::command("DROP INDEX"))
        }
        Statement::AlterTable { table, action } => exec_alter(st, tx, table, action, params, notices),
        Statement::Truncate { tables } => {
            let mut oids = Vec::new();
            for t in tables {
                oids.push(st.table_oid(t).ok_or_else(|| PgError::new("42P01", format!("relation \"{t}\" does not exist")))?);
            }
            for oid in oids {
                st.truncate(tx, oid)?;
            }
            Ok(QueryResult::command("TRUNCATE TABLE"))
        }
        Statement::Copy(_) | Statement::Begin | Statement::StartTransaction | Statement::BeginIso { .. } | Statement::Savepoint(_) | Statement::ReleaseSavepoint(_) | Statement::RollbackTo(_) | Statement::SetTransaction { .. } | Statement::Commit | Statement::Rollback | Statement::Set { .. } | Statement::Show { .. } | Statement::Empty => {
            Err(PgError::internal("unexpected utility statement"))
        }
    }
}

/// Statements that run with the storage shared: queries and row changes.
fn exec_statement_shared(st: &Storage, tx: &mut Transaction, stmt: &Statement, params: &[Value], cache: Option<(&mut PlanSlot, u64)>) -> Result<QueryResult> {
    if st.is_read_only() {
        if let Some(cmd) = write_command(stmt) {
            return Err(read_only_error(cmd));
        }
    }
    match stmt {
        Statement::Select(q) => {
            if q.lock {
                lock_selected_rows(st, tx, q, params)?;
            }
            exec_select(st, tx, q, params, cache)
        }
        Statement::Insert(ins) => exec_insert(st, tx, ins, params),
        Statement::Update(up) => exec_update(st, tx, up, params),
        Statement::Delete(del) => exec_delete(st, tx, del, params),
        Statement::Explain(inner) => {
            let mut p = Planner::new(st);
            p.param_types = vec![DataType::Unknown; params.len()];
            let plan = match inner.as_ref() {
                Statement::Select(q) => p.plan_query(q)?.plan,
                Statement::Update(u) => {
                    let (plan, _) = p.plan_modify_scan(&u.table, u.alias.as_deref(), &u.from, u.selection.as_ref())?;
                    Plan::Project { input: Box::new(plan), exprs: vec![] }
                }
                Statement::Delete(d) => {
                    let (plan, _) = p.plan_modify_scan(&d.table, d.alias.as_deref(), &d.using, d.selection.as_ref())?;
                    plan
                }
                _ => return Err(PgError::new("0A000", "EXPLAIN is only supported for SELECT, UPDATE and DELETE")),
            };
            let mut lines = Vec::new();
            match inner.as_ref() {
                Statement::Update(u) => {
                    lines.push(format!("Update on {}", u.table));
                    let mut sub = Vec::new();
                    plan.explain(&mut sub, 1);
                    lines.extend(sub);
                }
                Statement::Delete(d) => {
                    lines.push(format!("Delete on {}", d.table));
                    let mut sub = Vec::new();
                    plan.explain(&mut sub, 1);
                    lines.extend(sub);
                }
                _ => plan.explain(&mut lines, 0),
            }
            Ok(QueryResult {
                columns: Some(vec![("QUERY PLAN".into(), DataType::Text)]),
                rows: lines.into_iter().map(|l| vec![Value::Text(l)]).collect(),
                tag: "EXPLAIN".into(),
            })
        }
        _ => Err(PgError::internal("statement needs exclusive access")),
    }
}

/// The command name PostgreSQL reports when a read-only server refuses a
/// statement (None for statements that only read).
fn write_command(stmt: &Statement) -> Option<&'static str> {
    Some(match stmt {
        Statement::Insert(_) => "INSERT",
        Statement::Update(_) => "UPDATE",
        Statement::Delete(_) => "DELETE",
        Statement::CreateTable(ct) if ct.as_query.is_some() => "CREATE TABLE AS",
        Statement::CreateTable(_) => "CREATE TABLE",
        Statement::DropTable { .. } => "DROP TABLE",
        Statement::CreateIndex(_) => "CREATE INDEX",
        Statement::DropIndex { .. } => "DROP INDEX",
        Statement::AlterTable { .. } => "ALTER TABLE",
        Statement::Truncate { .. } => "TRUNCATE TABLE",
        _ => return None,
    })
}

/// Assignment coercion of a value to a column type (INSERT/UPDATE).
fn assignment_check(col: &Column, src: DataType) -> Result<()> {
    let ok = src == DataType::Unknown
        || src == col.ty
        || (src.is_numeric() && col.ty.is_numeric())
        || col.ty.is_string()
        || (src.is_string() && col.ty.is_string())
        || (matches!(src, DataType::Date | DataType::Timestamp | DataType::Timestamptz)
            && matches!(col.ty, DataType::Date | DataType::Timestamp | DataType::Timestamptz));
    if ok {
        Ok(())
    } else {
        Err(PgError::new(
            "42804",
            format!("column \"{}\" is of type {} but expression is of type {}", col.name, col.ty.name(), src.name()),
        )
        .with_hint("You will need to rewrite or cast the expression."))
    }
}

fn parse_default(sql: &str) -> Result<Expr> {
    let tokens = crate::lexer::Lexer::tokenize(sql)?;
    let mut p = Parser::from_tokens(tokens);
    p.parse_expr()
}

fn bind_default(p: &mut Planner, col: &Column) -> Result<Option<BExpr>> {
    match &col.default {
        None => Ok(None),
        Some(sql) => {
            let e = parse_default(sql)?;
            p.push_scope(Scope::default());
            let r = p.bind_expr(&e);
            p.pop_scope();
            let (b, _) = r?;
            Ok(Some(BExpr::Func { name: "__assign__".into(), args: vec![b], ty: col.ty }))
        }
    }
}

fn exec_insert(st: &Storage, tx: &mut Transaction, ins: &Insert, params: &[Value]) -> Result<QueryResult> {
    let def = st
        .table(&ins.table)
        .cloned()
        .ok_or_else(|| PgError::new("42P01", format!("relation \"{}\" does not exist", ins.table)).at_loc(ins.table_loc))?;
    // target columns
    let targets: Vec<usize> = match &ins.columns {
        Some(cols) => {
            let mut v = Vec::new();
            for (k, c) in cols.iter().enumerate() {
                let loc = ins.column_locs.get(k).copied().unwrap_or_default();
                let i = def.column_index(c).ok_or_else(|| {
                    PgError::new("42703", format!("column \"{c}\" of relation \"{}\" does not exist", def.name)).at_loc(loc)
                })?;
                if v.contains(&i) {
                    return Err(PgError::new("42701", format!("column \"{c}\" specified more than once")).at_loc(loc));
                }
                v.push(i);
            }
            v
        }
        None => (0..def.columns.len()).collect(),
    };
    let returning = expand_returning(&ins.returning, &def, &ins.table);

    // Bind everything first (planner borrows storage immutably).
    enum Src {
        Rows(Vec<Vec<Option<BExpr>>>),
        Query(Plan),
        Defaults,
    }
    let (src, defaults, ret_exprs, ret_cols, tables) = {
        let mut p = Planner::new(st);
        p.param_types = vec![DataType::Unknown; params.len()];
        let mut defaults = Vec::new();
        for c in &def.columns {
            defaults.push(bind_default(&mut p, c)?);
        }
        let src = match &ins.source {
            InsertSource::DefaultValues => Src::Defaults,
            InsertSource::Values(rows) => {
                let mut out = Vec::new();
                p.push_scope(Scope::default());
                let r = (|| {
                    for row in rows {
                        if row.len() > targets.len() {
                            return Err(PgError::new("42601", "INSERT has more expressions than target columns")
                                .at_loc(row[targets.len()].start_loc()));
                        }
                        if row.len() < targets.len() && ins.columns.is_some() {
                            return Err(PgError::new("42601", "INSERT has more target columns than expressions")
                                .at_loc(ins.column_locs.get(row.len()).copied().unwrap_or_default()));
                        }
                        let mut br = Vec::new();
                        for (k, e) in row.iter().enumerate() {
                            if matches!(e, Expr::Function { name, .. } if name == "__default__") {
                                br.push(None);
                                continue;
                            }
                            let col = &def.columns[targets[k]];
                            let (b, t) = p.bind_expr(e)?;
                            assignment_check(col, t).map_err(|er| er.at_loc(e.start_loc()))?;
                            let b = if t == DataType::Unknown { p.cast_unknown(b, col.ty)? } else { p.assign_coerce(b, t, col.ty)? };
                            br.push(Some(b));
                        }
                        out.push(br);
                    }
                    Ok(())
                })();
                p.pop_scope();
                r?;
                Src::Rows(out)
            }
            InsertSource::Query(q) => {
                p.keep_unknown = true;
                let mut pq = p.plan_query(q)?;
                for k in 0..pq.cols.len().min(targets.len()) {
                    if pq.cols[k].ty == DataType::Unknown {
                        let ty = def.columns[targets[k]].ty.without_typmod();
                        if p.coerce_output(&mut pq.plan, k, ty)? {
                            pq.cols[k].ty = ty;
                        } else {
                            pq.cols[k].ty = DataType::Text;
                        }
                    }
                }
                if pq.cols.len() > targets.len() {
                    return Err(PgError::new("42601", "INSERT has more expressions than target columns")
                        .at_loc(query_target_loc(q, targets.len())));
                }
                for (k, c) in pq.cols.iter().enumerate() {
                    assignment_check(&def.columns[targets[k]], c.ty).map_err(|e| e.at_loc(query_target_loc(q, k)))?;
                }
                let mut plan = pq.plan;
                if pq.cols.iter().enumerate().any(|(k, c)| c.ty != def.columns[targets[k]].ty && c.ty.is_datetime()) {
                    let mut exprs = Vec::new();
                    for (k, c) in pq.cols.iter().enumerate() {
                        let col = BExpr::Col { depth: 0, idx: k };
                        exprs.push(p.assign_coerce(col, c.ty, def.columns[targets[k]].ty)?);
                    }
                    plan = Plan::Project { input: Box::new(plan), exprs };
                }
                Src::Query(plan)
            }
        };
        let (re, rc) = if returning.is_empty() {
            (vec![], vec![])
        } else {
            p.push_scope(table_scope(&def, &ins.table));
            let r = bind_returning(&mut p, &returning);
            p.pop_scope();
            r?
        };
        (src, defaults, re, rc, p.used_tables())
    };

    let locks = st.lock_tables(&tables, &[def.oid]);
    let mut ex = Executor::new(st, tx, params);
    // Produce the provided values for each row (None = use default).
    let provided: Vec<Vec<Option<Value>>> = match src {
        Src::Defaults => vec![vec![]],
        Src::Rows(rows) => {
            let mut out = Vec::new();
            for r in rows {
                let env = Env { row: &[], parent: None };
                let mut vals = Vec::new();
                for e in r {
                    vals.push(match e {
                        Some(e) => Some(ex.eval(&e, &env)?),
                        None => None,
                    });
                }
                out.push(vals);
            }
            out
        }
        Src::Query(plan) => ex.exec(&plan, None)?.into_iter().map(|r| r.into_iter().map(Some).collect()).collect(),
    };
    let mut fulls = Vec::with_capacity(provided.len());
    for vals in provided {
        let mut row = vec![None; def.columns.len()];
        for (k, v) in vals.into_iter().enumerate() {
            row[targets[k]] = v.map(Some).unwrap_or(None);
        }
        let mut full = Vec::with_capacity(def.columns.len());
        for (i, c) in def.columns.iter().enumerate() {
            let v = match row[i].take() {
                Some(v) => v.assign(c.ty)?,
                None => match &defaults[i] {
                    Some(d) => {
                        let env = Env { row: &[], parent: None };
                        ex.eval(d, &env)?
                    }
                    None => Value::Null,
                },
            };
            full.push(v);
        }
        fulls.push(full);
    }
    let snap = ex.snap.clone();
    drop(ex);
    let mut count = 0;
    let mut inserted = Vec::new();
    let keep = !ret_exprs.is_empty();
    for full in fulls {
        // the row is only needed afterwards for RETURNING
        let copy = if keep { Some(full.clone()) } else { None };
        match st.insert(&locks, tx, def.oid, full) {
            Ok(_) => {}
            Err(e) if e.code == "23505" && ins.on_conflict_do_nothing => continue,
            Err(e) => return Err(e),
        }
        count += 1;
        if let Some(full) = copy {
            inserted.push(full);
        }
    }
    let mut ret_rows = Vec::new();
    if !ret_exprs.is_empty() {
        let mut ex = Executor::with_snapshot(st, tx, params, snap);
        for full in &inserted {
            let env = Env { row: full, parent: None };
            let mut r = Vec::new();
            for e in &ret_exprs {
                r.push(ex.eval(e, &env)?);
            }
            ret_rows.push(r);
        }
    }
    Ok(QueryResult {
        columns: if returning.is_empty() { None } else { Some(ret_cols) },
        rows: ret_rows,
        tag: format!("INSERT 0 {count}"),
    })
}

fn exec_update(st: &Storage, tx: &mut Transaction, up: &Update, params: &[Value]) -> Result<QueryResult> {
    let def = st
        .table(&up.table)
        .cloned()
        .ok_or_else(|| PgError::new("42P01", format!("relation \"{}\" does not exist", up.table)).at_loc(up.table_loc))?;
    let alias = up.alias.clone().unwrap_or_else(|| up.table.clone());
    let returning = expand_returning(&up.returning, &def, &alias);
    let (plan, assigns, ret_exprs, ret_cols, tables) = {
        let mut p = Planner::new(st);
        p.param_types = vec![DataType::Unknown; params.len()];
        let (plan, scope) = p.plan_modify_scan(&up.table, up.alias.as_deref(), &up.from, up.selection.as_ref())?;
        p.push_scope(scope);
        let r = (|| {
            let mut assigns = Vec::new();
            for (ai, (col, e)) in up.assignments.iter().enumerate() {
                let aloc = up.assignment_locs.get(ai).copied().unwrap_or_default();
                let i = def.column_index(col).ok_or_else(|| {
                    PgError::new("42703", format!("column \"{col}\" of relation \"{}\" does not exist", def.name)).at_loc(aloc)
                })?;
                if assigns.iter().any(|(j, _)| *j == i) {
                    return Err(PgError::new("42601", format!("multiple assignments to same column \"{col}\"")));
                }
                let b = if matches!(e, Expr::Function { name, .. } if name == "__default__") {
                    match bind_default(&mut p, &def.columns[i])? {
                        Some(b) => b,
                        None => BExpr::Const(Value::Null),
                    }
                } else {
                    let (b, t) = p.bind_expr(e)?;
                    assignment_check(&def.columns[i], t).map_err(|er| er.at_loc(e.start_loc()))?;
                    if t == DataType::Unknown { p.cast_unknown(b, def.columns[i].ty)? } else { p.assign_coerce(b, t, def.columns[i].ty)? }
                };
                assigns.push((i, b));
            }
            let (re, rc) = if returning.is_empty() { (vec![], vec![]) } else { bind_returning(&mut p, &returning)? };
            Ok::<_, PgError>((assigns, re, rc))
        })();
        p.pop_scope();
        let (a, re, rc) = r?;
        (plan, a, re, rc, p.used_tables())
    };
    let locks = st.lock_tables(&tables, &[def.oid]);
    let mut ex = Executor::new(st, tx, params);
    let ncols = def.columns.len();
    let tys: Vec<DataType> = assigns.iter().map(|(i, _)| def.columns[*i].ty).collect();
    let mut updates: Vec<(u64, Row)> = match ex.par_update_rows(&plan, ncols, &assigns, &tys)? {
        Some(u) => u,
        None => {
            let mut updates = Vec::new();
            ex.for_each_row(&plan, None, &mut |ex, row| {
                let tid = row[ncols].as_i64().unwrap() as u64;
                let mut newv: Row = row[..ncols].to_vec();
                let env = Env { row, parent: None };
                for (i, e) in &assigns {
                    newv[*i] = ex.eval(e, &env)?.assign(def.columns[*i].ty)?;
                }
                updates.push((tid, newv));
                Ok(true)
            })?;
            updates
        }
    };
    let snap = ex.snap.clone();
    drop(ex);
    if !up.from.is_empty() {
        // a target row joined to several FROM rows is updated once
        let mut seen = std::collections::HashSet::new();
        updates.retain(|(tid, _)| seen.insert(*tid));
    }
    let count = updates.len();
    if ret_exprs.is_empty() {
        for (tid, newv) in updates.drain(..) {
            st.update(&locks, tx, def.oid, tid, newv)?;
        }
    } else {
        for (tid, newv) in &updates {
            st.update(&locks, tx, def.oid, *tid, newv.clone())?;
        }
    }
    let mut ret_rows = Vec::new();
    if !ret_exprs.is_empty() {
        let mut ex = Executor::with_snapshot(st, tx, params, snap);
        for (_, newv) in &updates {
            let env = Env { row: newv, parent: None };
            let mut r = Vec::new();
            for e in &ret_exprs {
                r.push(ex.eval(e, &env)?);
            }
            ret_rows.push(r);
        }
    }
    Ok(QueryResult { columns: if returning.is_empty() { None } else { Some(ret_cols) }, rows: ret_rows, tag: format!("UPDATE {count}") })
}

fn exec_delete(st: &Storage, tx: &mut Transaction, del: &Delete, params: &[Value]) -> Result<QueryResult> {
    let def = st
        .table(&del.table)
        .cloned()
        .ok_or_else(|| PgError::new("42P01", format!("relation \"{}\" does not exist", del.table)).at_loc(del.table_loc))?;
    let alias = del.alias.clone().unwrap_or_else(|| del.table.clone());
    let returning = expand_returning(&del.returning, &def, &alias);
    let (plan, ret_exprs, ret_cols, tables) = {
        let mut p = Planner::new(st);
        p.param_types = vec![DataType::Unknown; params.len()];
        let (plan, scope) = p.plan_modify_scan(&del.table, del.alias.as_deref(), &del.using, del.selection.as_ref())?;
        p.push_scope(scope);
        let r = if returning.is_empty() { Ok((vec![], vec![])) } else { bind_returning(&mut p, &returning) };
        p.pop_scope();
        let (re, rc) = r?;
        (plan, re, rc, p.used_tables())
    };
    let locks = st.lock_tables(&tables, &[def.oid]);
    let mut ex = Executor::new(st, tx, params);
    let rows = ex.exec(&plan, None)?;
    let snap = ex.snap.clone();
    drop(ex);
    let ncols = def.columns.len();
    let rows = if del.using.is_empty() {
        rows
    } else {
        let mut seen = std::collections::HashSet::new();
        rows.into_iter().filter(|r| seen.insert(r[ncols].as_i64().unwrap())).collect()
    };
    for row in &rows {
        let tid = row[ncols].as_i64().unwrap() as u64;
        st.delete(&locks, tx, def.oid, tid)?;
    }
    let mut ret_rows = Vec::new();
    if !ret_exprs.is_empty() {
        let mut ex = Executor::with_snapshot(st, tx, params, snap);
        for row in &rows {
            let env = Env { row, parent: None };
            let mut r = Vec::new();
            for e in &ret_exprs {
                r.push(ex.eval(e, &env)?);
            }
            ret_rows.push(r);
        }
    }
    Ok(QueryResult { columns: if returning.is_empty() { None } else { Some(ret_cols) }, rows: ret_rows, tag: format!("DELETE {}", rows.len()) })
}

fn validate_default(st: &Storage, e: &Expr, ty: DataType) -> Result<String> {
    fn has_sub(e: &Expr) -> bool {
        matches!(e, Expr::ScalarSubquery(..) | Expr::Exists { .. } | Expr::InSubquery { .. }) || {
            let s = format!("{e:?}");
            s.contains("ScalarSubquery") || s.contains("Exists {") || s.contains("InSubquery")
        }
    }
    if has_sub(e) {
        return Err(PgError::new("0A000", "cannot use subquery in DEFAULT expression"));
    }
    let mut p = Planner::new(st);
    p.push_scope(Scope::default());
    let r = p.bind_expr(e);
    p.pop_scope();
    let (_, t) = r.map_err(|err| {
        if err.code == "42703" {
            let mut e = PgError::new("0A000", "cannot use column reference in DEFAULT expression");
            e.position = err.position;
            e
        } else {
            err
        }
    })?;
    if t != DataType::Unknown && !(t == ty || (t.is_numeric() && ty.is_numeric()) || ty.is_string() || (t.is_string() && ty.is_string())) {
        return Err(PgError::new(
            "42804",
            format!("column is of type {} but default expression is of type {}", ty.name(), t.name()),
        ));
    }
    Ok(expr_to_sql(e))
}

fn unique_index_name(st: &Storage, base: &str) -> String {
    if !st.index_name_taken(base) {
        return base.to_string();
    }
    let mut i = 1;
    loop {
        let n = format!("{base}{i}");
        if !st.index_name_taken(&n) {
            return n;
        }
        i += 1;
    }
}

fn exec_create_table(
    st: &mut Storage,
    tx: &mut Transaction,
    ct: &CreateTable,
    params: &[Value],
    notices: &mut Vec<(String, String)>,
) -> Result<QueryResult> {
    if st.table(&ct.name).is_some() {
        if ct.if_not_exists {
            notice(notices, format!("relation \"{}\" already exists, skipping", ct.name));
            return Ok(QueryResult::command("CREATE TABLE"));
        }
        return Err(PgError::new("42P07", format!("relation \"{}\" already exists", ct.name)));
    }
    if let Some(q) = &ct.as_query {
        let (pq, tables) = {
            let mut p = Planner::new(st);
            (p.plan_query(q)?, p.used_tables())
        };
        let mut seen = std::collections::HashSet::new();
        let mut columns = Vec::new();
        for c in &pq.cols {
            if !seen.insert(c.name.clone()) {
                return Err(PgError::new("42701", format!("column \"{}\" specified more than once", c.name)));
            }
            columns.push(Column { name: c.name.clone(), ty: if c.ty == DataType::Unknown { DataType::Text } else { c.ty }, not_null: false, default: None });
        }
        let def = TableDef { oid: st.alloc_oid(), name: ct.name.clone(), columns, indexes: vec![] };
        let oid = def.oid;
        st.create_table(tx, def)?;
        let st: &Storage = st;
        let locks = st.lock_tables(&tables, &[oid]);
        let rows = {
            let mut ex = Executor::new(st, tx, params);
            ex.exec(&pq.plan, None)?
        };
        let n = rows.len();
        for r in rows {
            st.insert(&locks, tx, oid, r)?;
        }
        return Ok(QueryResult::command(format!("SELECT {n}")));
    }

    let mut columns = Vec::new();
    let mut pk: Option<Vec<usize>> = None;
    let mut uniques: Vec<Vec<usize>> = Vec::new();
    let mut seqs = Vec::new();
    for (i, cd) in ct.columns.iter().enumerate() {
        if ct.columns[..i].iter().any(|c| c.name == cd.name) {
            return Err(PgError::new("42701", format!("column \"{}\" specified more than once", cd.name)));
        }
        let default = if cd.serial {
            let seq = format!("{}_{}_seq", ct.name, cd.name);
            seqs.push(seq.clone());
            Some(format!("nextval('{seq}')"))
        } else {
            match &cd.default {
                Some(e) => Some(validate_default(st, e, cd.ty)?),
                None => None,
            }
        };
        columns.push(Column { name: cd.name.clone(), ty: cd.ty, not_null: cd.not_null, default });
        if cd.primary_key {
            if pk.is_some() {
                return Err(PgError::new("42P16", format!("multiple primary keys for table \"{}\" are not allowed", ct.name)).at_loc(cd.pk_loc));
            }
            pk = Some(vec![i]);
        }
        if cd.unique {
            uniques.push(vec![i]);
        }
    }
    let resolve = |names: &[String], columns: &[Column]| -> Result<Vec<usize>> {
        names
            .iter()
            .map(|n| {
                columns.iter().position(|c| &c.name == n).ok_or_else(|| {
                    PgError::new("42703", format!("column \"{n}\" named in key does not exist"))
                })
            })
            .collect()
    };
    if let Some(cols) = &ct.primary_key {
        if pk.is_some() {
            return Err(PgError::new("42P16", format!("multiple primary keys for table \"{}\" are not allowed", ct.name)).at_loc(ct.pk_loc));
        }
        let idx = resolve(cols, &columns)?;
        for &i in &idx {
            columns[i].not_null = true;
        }
        pk = Some(idx);
    }
    for u in &ct.uniques {
        uniques.push(resolve(u, &columns)?);
    }
    let oid = st.alloc_oid();
    let mut indexes = Vec::new();
    let mut reserved: Vec<String> = Vec::new();
    let mut pick_name = |st: &Storage, base: String| {
        let mut n = unique_index_name(st, &base);
        let mut k = 1;
        while reserved.contains(&n) {
            n = format!("{base}{k}");
            k += 1;
        }
        reserved.push(n.clone());
        n
    };
    if let Some(cols) = pk {
        let name = pick_name(st, format!("{}_pkey", ct.name));
        indexes.push(st.new_index_def(name, cols, true, true, true));
    }
    for u in uniques {
        let colnames: Vec<&str> = u.iter().map(|&i| columns[i].name.as_str()).collect();
        let name = pick_name(st, format!("{}_{}_key", ct.name, colnames.join("_")));
        indexes.push(st.new_index_def(name, u, true, false, true));
    }
    for s in &seqs {
        st.create_sequence(tx, s)?;
    }
    st.create_table(tx, TableDef { oid, name: ct.name.clone(), columns, indexes })?;
    Ok(QueryResult::command("CREATE TABLE"))
}

fn exec_create_index(st: &mut Storage, tx: &mut Transaction, ci: &CreateIndex, notices: &mut Vec<(String, String)>) -> Result<QueryResult> {
    let mut def = st
        .table(&ci.table)
        .cloned()
        .ok_or_else(|| PgError::new("42P01", format!("relation \"{}\" does not exist", ci.table)))?;
    let mut cols = Vec::new();
    for c in &ci.columns {
        cols.push(def.column_index(c).ok_or_else(|| PgError::new("42703", format!("column \"{c}\" does not exist")))?);
    }
    let name = match &ci.name {
        Some(n) => {
            if st.index_name_taken(n) {
                if ci.if_not_exists {
                    notice(notices, format!("relation \"{n}\" already exists, skipping"));
                    return Ok(QueryResult::command("CREATE INDEX"));
                }
                return Err(PgError::new("42P07", format!("relation \"{n}\" already exists")));
            }
            n.clone()
        }
        None => unique_index_name(st, &format!("{}_{}_idx", ci.table, ci.columns.join("_"))),
    };
    if ci.unique {
        st.check_unique_buildable(def.oid, &cols, &name)?;
    }
    let idx = st.new_index_def(name, cols, ci.unique, false, false);
    def.indexes.push(idx);
    st.alter_table(tx, def, Rewrite::None)?;
    Ok(QueryResult::command("CREATE INDEX"))
}

fn exec_alter(
    st: &mut Storage,
    tx: &mut Transaction,
    table: &str,
    action: &AlterAction,
    params: &[Value],
    notices: &mut Vec<(String, String)>,
) -> Result<QueryResult> {
    let mut def = st
        .table(table)
        .cloned()
        .ok_or_else(|| PgError::new("42P01", format!("relation \"{table}\" does not exist")))?;
    match action {
        AlterAction::AddColumn(cd) => {
            if def.column_index(&cd.name).is_some() {
                return Err(PgError::new("42701", format!("column \"{}\" of relation \"{}\" already exists", cd.name, def.name)));
            }
            let has_rows = st.rel(def.oid)?.heap().tuples.values().next().is_some();
            if cd.serial && has_rows {
                return Err(PgError::new("0A000", "adding a serial column to a non-empty table is not supported yet"));
            }
            let default = if cd.serial {
                let seq = format!("{}_{}_seq", def.name, cd.name);
                st.create_sequence(tx, &seq)?;
                Some(format!("nextval('{seq}')"))
            } else {
                match &cd.default {
                    Some(e) => Some(validate_default(st, e, cd.ty)?),
                    None => None,
                }
            };
            let col = Column { name: cd.name.clone(), ty: cd.ty, not_null: cd.not_null, default };
            // evaluate default once for existing rows
            let fill = {
                let b = {
                    let mut p = Planner::new(st);
                    bind_default(&mut p, &col)?
                };
                match b {
                    Some(b) => {
                        let mut ex = Executor::new(st, tx, params);
                        ex.eval(&b, &Env { row: &[], parent: None })?
                    }
                    None => Value::Null,
                }
            };
            if col.not_null && fill.is_null() && has_rows {
                return Err(PgError::new("23502", format!("column \"{}\" of relation \"{}\" contains null values", col.name, def.name)));
            }
            let ci = def.columns.len();
            def.columns.push(col);
            if cd.primary_key {
                if def.indexes.iter().any(|i| i.primary) {
                    return Err(PgError::new("42P16", format!("multiple primary keys for table \"{}\" are not allowed", def.name)));
                }
                let name = unique_index_name(st, &format!("{}_pkey", def.name));
                let idx = st.new_index_def(name, vec![ci], true, true, true);
                def.indexes.push(idx);
            } else if cd.unique {
                let name = unique_index_name(st, &format!("{}_{}_key", def.name, cd.name));
                let idx = st.new_index_def(name, vec![ci], true, false, true);
                def.indexes.push(idx);
            }
            if has_rows && def.indexes.iter().any(|i| i.unique && i.columns == vec![ci]) && !fill.is_null() {
                let n = st.rel(def.oid)?.heap().tuples.len();
                if n > 1 {
                    return Err(PgError::new("23505", "could not create unique index").with_detail("Key is duplicated."));
                }
            }
            st.alter_table(tx, def, Rewrite::AddColumn(fill))?;
        }
        AlterAction::DropColumn { name, if_exists } => {
            let Some(ci) = def.column_index(name) else {
                if *if_exists {
                    notice(notices, format!("column \"{name}\" of relation \"{}\" does not exist, skipping", def.name));
                    return Ok(QueryResult::command("ALTER TABLE"));
                }
                return Err(PgError::new("42703", format!("column \"{name}\" of relation \"{}\" does not exist", def.name)));
            };
            def.columns.remove(ci);
            def.indexes.retain(|i| !i.columns.contains(&ci));
            for i in def.indexes.iter_mut() {
                for c in i.columns.iter_mut() {
                    if *c > ci {
                        *c -= 1;
                    }
                }
            }
            st.alter_table(tx, def, Rewrite::DropColumn(ci))?;
        }
        AlterAction::RenameColumn { from, to } => {
            let ci = def
                .column_index(from)
                .ok_or_else(|| PgError::new("42703", format!("column \"{from}\" does not exist")))?;
            if def.column_index(to).is_some() {
                return Err(PgError::new("42701", format!("column \"{to}\" of relation \"{}\" already exists", def.name)));
            }
            def.columns[ci].name = to.clone();
            st.alter_table(tx, def, Rewrite::None)?;
        }
        AlterAction::RenameTable { to } => {
            if st.table(to).is_some() {
                return Err(PgError::new("42P07", format!("relation \"{to}\" already exists")));
            }
            def.name = to.clone();
            st.alter_table(tx, def, Rewrite::None)?;
        }
    }
    let _ = quote_ident;
    Ok(QueryResult::command("ALTER TABLE"))
}

/// Location of the k-th output expression of a query (for INSERT ... SELECT errors).
fn query_target_loc(q: &Query, k: usize) -> Loc {
    let mut body = &q.body;
    loop {
        match body {
            SetExpr::SetOp { left, .. } => body = left,
            SetExpr::Query(q) => body = &q.body,
            _ => break,
        }
    }
    match body {
        SetExpr::Select(s) => match s.projection.get(k) {
            Some(SelectItem::Expr { expr, .. }) => expr.start_loc(),
            _ => Loc::none(),
        },
        SetExpr::Values(rows) => rows.first().and_then(|r| r.get(k)).map(|e| e.start_loc()).unwrap_or_default(),
        _ => Loc::none(),
    }
}

/// GUC names are case-insensitive but SHOW labels the column with the
/// canonical spelling.
fn guc_display_name(key: &str) -> String {
    match key {
        "datestyle" => "DateStyle".into(),
        "timezone" => "TimeZone".into(),
        "intervalstyle" => "IntervalStyle".into(),
        k => k.to_string(),
    }
}
