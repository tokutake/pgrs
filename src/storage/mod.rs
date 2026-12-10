//! Storage manager: catalog, heaps, MVCC, write-ahead log and checkpoints.
//!
//! Durability model (a simplified version of PostgreSQL's):
//!  * Every committed transaction appends one WAL record (its redo ops) and
//!    fsyncs before the commit is acknowledged.
//!  * A checkpoint writes every heap as 8 KiB pages into a fresh generation
//!    directory, then atomically replaces the control/catalog file that
//!    remembers the generation and the last WAL LSN it covers.
//!  * Recovery loads the last checkpoint and replays WAL records after it.

pub mod catalog;
pub mod codec;
pub mod heap;
pub mod mvcc;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};

use catalog::{Column, IndexDef, Oid, TableDef, FIRST_NORMAL_OID};
use codec::{crc32, Dec, Enc};
use heap::{Heap, Key, Tid, Tuple};
use mvcc::{Cid, Clog, Snapshot, TxStatus, Xid, FIRST_NORMAL_XID, FROZEN_XID, INVALID_XID};

use crate::error::{PgError, Result};
use crate::types::Value;

const CONTROL_FILE: &str = "pg_control";
const WAL_FILE: &str = "pg_wal";
const MAGIC: &[u8; 4] = b"PGRS";
const FORMAT_VERSION: u32 = 1;
/// Checkpoint once the WAL grows beyond this size (and no xact is running).
const CHECKPOINT_WAL_SIZE: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct Sequence {
    pub last_value: i64,
    pub is_called: bool,
}

/// Redo operations recorded in the WAL.
#[derive(Debug, Clone)]
pub enum WalOp {
    Insert { oid: Oid, tid: Tid, values: Vec<Value> },
    Delete { oid: Oid, tid: Tid },
    CreateTable(TableDef),
    DropTable(Oid),
    /// Replace a table's definition, optionally rewriting its rows.
    AlterTable { def: TableDef, rewrite: Rewrite },
    Truncate(Oid),
    SetSequence { name: String, last_value: i64, is_called: bool },
    DropSequence(String),
}

#[derive(Debug, Clone)]
pub enum Rewrite {
    None,
    AddColumn(Value),
    DropColumn(usize),
}

/// Undo operations used to roll back a transaction or a single statement.
#[derive(Debug)]
enum UndoOp {
    Insert { oid: Oid, tid: Tid },
    SetXmax { oid: Oid, tid: Tid, old_xmax: Xid, old_cmax: Cid },
    CreateTable(Oid),
    RestoreTable { def: TableDef, heap: Heap },
    DropSequence(String),
    RestoreSequence(String, Sequence),
}

/// Per-transaction state owned by a session.
impl Transaction {
    /// A read-only transaction that is not registered with the storage.
    pub fn virtual_tx() -> Transaction {
        Transaction {
            xid: Storage::VIRTUAL_XID,
            cid: 0,
            redo: Vec::new(),
            undo: Vec::new(),
            stmt_undo_mark: 0,
            stmt_redo_mark: 0,
            touched_sequences: HashSet::new(),
            wrote: false,
            currvals: HashMap::new(),
        }
    }
}

#[derive(Debug)]
pub struct Transaction {
    pub xid: Xid,
    pub cid: Cid,
    redo: Vec<WalOp>,
    undo: Vec<UndoOp>,
    stmt_undo_mark: usize,
    stmt_redo_mark: usize,
    pub touched_sequences: HashSet<String>,
    pub wrote: bool,
    /// Session-level currval() state, carried in by the session.
    pub currvals: HashMap<String, i64>,
}

/// Flushes the WAL for committing transactions. Several transactions that
/// wait at the same time share one fsync (group commit).
#[derive(Debug)]
pub struct WalFlusher {
    file: File,
    /// Highest record number known to be on disk.
    flushed: Mutex<u64>,
    /// Number of records written so far.
    written: AtomicU64,
}

impl WalFlusher {
    /// Wait until record `seq` is on disk.
    pub fn flush_upto(&self, seq: u64) -> Result<()> {
        let mut flushed = self.flushed.lock().unwrap_or_else(|p| p.into_inner());
        if *flushed >= seq {
            return Ok(());
        }
        let target = self.written.load(AtomicOrdering::SeqCst);
        self.file.sync_data()?;
        *flushed = target;
        Ok(())
    }
}

pub struct Relation {
    pub def: TableDef,
    pub heap: Heap,
}

pub struct Storage {
    data_dir: Option<PathBuf>,
    relations: HashMap<Oid, Relation>,
    names: HashMap<String, Oid>,
    pub sequences: std::sync::Mutex<BTreeMap<String, Sequence>>,
    next_oid: Oid,
    next_xid: Xid,
    pub clog: Clog,
    active: HashSet<Xid>,
    waiting: HashMap<Xid, Xid>,
    wal: Option<File>,
    flusher: Option<Arc<WalFlusher>>,
    wal_size: u64,
    next_lsn: u64,
    checkpoint_gen: u64,
    dead_tuples: usize,
}

impl Storage {
    pub fn in_memory() -> Storage {
        Storage {
            data_dir: None,
            relations: HashMap::new(),
            names: HashMap::new(),
            sequences: std::sync::Mutex::new(BTreeMap::new()),
            next_oid: FIRST_NORMAL_OID,
            next_xid: FIRST_NORMAL_XID,
            clog: Clog::default(),
            active: HashSet::new(),
            waiting: HashMap::new(),
            wal: None,
            flusher: None,
            wal_size: 0,
            next_lsn: 1,
            checkpoint_gen: 0,
            dead_tuples: 0,
        }
    }

    /// Open (or initialise) a data directory and run crash recovery.
    pub fn open(dir: &Path) -> Result<Storage> {
        fs::create_dir_all(dir)?;
        let mut s = Storage::in_memory();
        s.data_dir = Some(dir.to_path_buf());
        let control = dir.join(CONTROL_FILE);
        let mut redo_lsn = 0;
        if control.exists() {
            redo_lsn = s.load_checkpoint(&control)?;
        }
        s.next_lsn = redo_lsn + 1;
        let replayed = s.replay_wal(redo_lsn)?;
        let wal = OpenOptions::new().create(true).append(true).open(dir.join(WAL_FILE))?;
        s.flusher = Some(Arc::new(WalFlusher { file: wal.try_clone()?, flushed: Mutex::new(0), written: AtomicU64::new(0) }));
        s.wal = Some(wal);
        s.wal_size = fs::metadata(dir.join(WAL_FILE))?.len();
        if !control.exists() || replayed > 0 {
            s.checkpoint()?;
        }
        Ok(s)
    }

    // ------------------------------------------------------------ catalog access

    pub fn table_oid(&self, name: &str) -> Option<Oid> {
        self.names.get(name).copied()
    }

    pub fn table(&self, name: &str) -> Option<&TableDef> {
        self.names.get(name).map(|oid| &self.relations[oid].def)
    }

    pub fn rel(&self, oid: Oid) -> Result<&Relation> {
        self.relations
            .get(&oid)
            .ok_or_else(|| PgError::new("42P01", format!("relation with OID {oid} does not exist")))
    }

    fn rel_mut(&mut self, oid: Oid) -> Result<&mut Relation> {
        self.relations
            .get_mut(&oid)
            .ok_or_else(|| PgError::new("42P01", format!("relation with OID {oid} does not exist")))
    }

    pub fn table_names(&self) -> Vec<String> {
        let mut v: Vec<String> = self.names.keys().cloned().collect();
        v.sort();
        v
    }

    pub fn alloc_oid(&mut self) -> Oid {
        let o = self.next_oid;
        self.next_oid += 1;
        o
    }

    pub fn index_name_taken(&self, name: &str) -> bool {
        self.names.contains_key(name)
            || self.relations.values().any(|r| r.def.indexes.iter().any(|i| i.name == name))
            || self.sequences.lock().unwrap().contains_key(name)
    }

    // ------------------------------------------------------------ transactions

    /// Transaction id used by read-only statements that run without a real
    /// transaction; no tuple ever carries it.
    pub const VIRTUAL_XID: Xid = Xid::MAX;

    pub fn begin(&mut self) -> Transaction {
        let xid = self.next_xid;
        self.next_xid += 1;
        self.clog.set(xid, TxStatus::InProgress);
        self.active.insert(xid);
        Transaction {
            xid,
            cid: 0,
            redo: Vec::new(),
            undo: Vec::new(),
            stmt_undo_mark: 0,
            stmt_redo_mark: 0,
            touched_sequences: HashSet::new(),
            wrote: false,
            currvals: HashMap::new(),
        }
    }

    pub fn snapshot(&self, tx: &Transaction) -> Snapshot {
        Snapshot {
            xid: tx.xid,
            cid: tx.cid,
            xmax: self.next_xid,
            active: {
                let mut a: Vec<Xid> = self.active.iter().copied().filter(|x| *x != tx.xid).collect();
                a.sort_unstable();
                a
            },
        }
    }

    /// Mark the beginning of a statement (for statement-level undo on retry).
    pub fn start_statement(&mut self, tx: &mut Transaction) {
        tx.stmt_undo_mark = tx.undo.len();
        tx.stmt_redo_mark = tx.redo.len();
    }

    /// Mark the end of a command: later commands see this one's effects.
    pub fn command_counter_increment(&mut self, tx: &mut Transaction) {
        tx.cid += 1;
    }

    /// Undo the effects of the current statement (used before a retry).
    pub fn undo_statement(&mut self, tx: &mut Transaction) {
        while tx.undo.len() > tx.stmt_undo_mark {
            let op = tx.undo.pop().unwrap();
            self.apply_undo(op);
        }
        tx.redo.truncate(tx.stmt_redo_mark);
    }

    fn apply_undo(&mut self, op: UndoOp) {
        match op {
            UndoOp::Insert { oid, tid } => {
                if let Some(r) = self.relations.get_mut(&oid) {
                    r.heap.remove_tuple(tid);
                }
            }
            UndoOp::SetXmax { oid, tid, old_xmax, old_cmax } => {
                if let Some(t) = self.relations.get_mut(&oid).and_then(|r| r.heap.tuples.get_mut(&tid)) {
                    t.xmax = old_xmax;
                    t.cmax = old_cmax;
                }
            }
            UndoOp::CreateTable(oid) => {
                if let Some(r) = self.relations.remove(&oid) {
                    self.names.remove(&r.def.name);
                }
            }
            UndoOp::RestoreTable { def, heap } => {
                if let Some(old) = self.relations.get(&def.oid) {
                    let n = old.def.name.clone();
                    self.names.remove(&n);
                }
                self.names.insert(def.name.clone(), def.oid);
                self.relations.insert(def.oid, Relation { def, heap });
            }
            UndoOp::DropSequence(name) => {
                self.sequences.lock().unwrap().remove(&name);
            }
            UndoOp::RestoreSequence(name, seq) => {
                self.sequences.lock().unwrap().insert(name, seq);
            }
        }
    }

    pub fn commit(&mut self, mut tx: Transaction) -> Result<()> {
        match self.commit_start(&mut tx) {
            Err(e) => {
                self.abort(tx);
                return Err(e);
            }
            Ok(Some((f, seq))) => {
                if let Err(e) = f.flush_upto(seq) {
                    self.abort(tx);
                    return Err(e);
                }
            }
            Ok(None) => {}
        }
        self.commit_finish(tx);
        Ok(())
    }

    /// First half of a commit: write the transaction's WAL record (without
    /// waiting for it to reach disk). Returns what to flush, if anything.
    /// The transaction stays in progress until `commit_finish`, so nobody
    /// sees its effects before the record is durable.
    pub fn commit_start(&mut self, tx: &mut Transaction) -> Result<Option<(Arc<WalFlusher>, u64)>> {
        // Sequences are non-transactional; log their current state.
        for name in std::mem::take(&mut tx.touched_sequences) {
            if let Some(s) = self.sequences.lock().unwrap().get(&name) {
                tx.redo.push(WalOp::SetSequence {
                    name,
                    last_value: s.last_value,
                    is_called: s.is_called,
                });
            }
        }
        if tx.redo.is_empty() {
            return Ok(None);
        }
        self.write_wal(&tx.redo)
    }

    /// Second half of a commit: make the transaction visible.
    pub fn commit_finish(&mut self, tx: Transaction) {
        self.clog.set(tx.xid, TxStatus::Committed);
        self.active.remove(&tx.xid);
        self.waiting.remove(&tx.xid);
        self.after_xact_end();
    }

    pub fn abort(&mut self, mut tx: Transaction) {
        while let Some(op) = tx.undo.pop() {
            self.apply_undo(op);
        }
        self.clog.set(tx.xid, TxStatus::Aborted);
        self.active.remove(&tx.xid);
        self.waiting.remove(&tx.xid);
        self.after_xact_end();
    }

    fn after_xact_end(&mut self) {
        if !self.active.is_empty() {
            return;
        }
        if self.wal_size > CHECKPOINT_WAL_SIZE {
            // A failed checkpoint is not fatal: the WAL still has everything.
            let _ = self.checkpoint();
        } else if self.dead_tuples > 10_000 {
            self.vacuum();
        }
    }

    pub fn xact_status(&self, xid: Xid) -> TxStatus {
        self.clog.get(xid)
    }

    /// Register that `me` waits for `other`; detects simple deadlock cycles.
    pub fn set_waiting(&mut self, me: Xid, other: Xid) -> Result<()> {
        let mut cur = other;
        let mut seen = HashSet::new();
        while let Some(&next) = self.waiting.get(&cur) {
            if next == me {
                return Err(PgError::new("40P01", "deadlock detected").with_detail(format!(
                    "Process waiting for transaction {other}, which is waiting for this transaction."
                )));
            }
            if !seen.insert(cur) {
                break;
            }
            cur = next;
        }
        self.waiting.insert(me, other);
        Ok(())
    }

    pub fn clear_waiting(&mut self, me: Xid) {
        self.waiting.remove(&me);
    }

    // ------------------------------------------------------------ tuple access

    /// Visible tuples of a relation, in physical order.
    pub fn scan<'a>(
        &'a self,
        oid: Oid,
        snap: &'a Snapshot,
    ) -> Result<impl Iterator<Item = (Tid, &'a [Value])> + 'a> {
        let rel = self.rel(oid)?;
        let clog = &self.clog;
        Ok(rel
            .heap
            .tuples
            .iter()
            .filter(move |(_, t)| snap.visible(t, clog))
            .map(|(tid, t)| (tid, t.values.as_slice())))
    }

    /// Slot range of a table's heap (see `scan_slots`).
    pub fn scan_bounds(&self, oid: Oid) -> Result<(usize, usize)> {
        Ok(self.rel(oid)?.heap.tuples.slot_bounds())
    }

    /// Visible tuples in heap slots `lo..hi`, in physical order. Scanning
    /// consecutive ranges yields the same rows as `scan`.
    pub fn scan_slots<'a>(&'a self, oid: Oid, snap: &'a Snapshot, lo: usize, hi: usize) -> Result<impl Iterator<Item = &'a [Value]> + 'a> {
        let rel = self.rel(oid)?;
        let clog = &self.clog;
        Ok(rel.heap.tuples.slot_range(lo, hi).filter(move |t| snap.visible(t, clog)).map(|t| t.values.as_slice()))
    }

    /// Like `scan_slots`, with each tuple's tid.
    pub fn scan_slots_tid<'a>(
        &'a self,
        oid: Oid,
        snap: &'a Snapshot,
        lo: usize,
        hi: usize,
    ) -> Result<impl Iterator<Item = (Tid, &'a [Value])> + 'a> {
        let rel = self.rel(oid)?;
        let clog = &self.clog;
        Ok(rel.heap.tuples.slot_range_tid(lo, hi).filter(move |(_, t)| snap.visible(t, clog)).map(|(tid, t)| (tid, t.values.as_slice())))
    }

    /// All visible tuples, borrowed from the heap.
    pub fn scan_rows<'a>(&'a self, oid: Oid, snap: &Snapshot) -> Result<Vec<&'a [Value]>> {
        let rel = self.rel(oid)?;
        Ok(rel.heap.tuples.values().filter(|t| snap.visible(t, &self.clog)).map(|t| t.values.as_slice()).collect())
    }

    /// Visible tuples matching an index key.
    pub fn index_lookup(
        &self,
        oid: Oid,
        index_no: usize,
        key: &Key,
        snap: &Snapshot,
    ) -> Result<Vec<(Tid, Vec<Value>)>> {
        let rel = self.rel(oid)?;
        let mut out = Vec::new();
        for tid in rel.heap.indexes[index_no].lookup(key) {
            if let Some(t) = rel.heap.tuples.get(tid) {
                if snap.visible(t, &self.clog) {
                    out.push((*tid, t.values.clone()));
                }
            }
        }
        Ok(out)
    }

    /// Whether searching a single integer index for `lo..=hi` beats a
    /// sequential scan: the range must cover at most a tenth of the index's
    /// key span (a uniform-distribution estimate, as no statistics exist).
    pub fn index_range_selective(&self, oid: Oid, index_no: usize, lo: Option<i64>, hi: Option<i64>) -> bool {
        let Ok(rel) = self.rel(oid) else { return false };
        let Some(idx) = rel.heap.indexes.get(index_no) else { return false };
        if idx.map.len() <= 1000 {
            return true;
        }
        let (Some((Key(a), _)), Some((Key(b), _))) = (idx.map.first_key_value(), idx.map.last_key_value()) else {
            return true;
        };
        let ([Value::Int(min)], [Value::Int(max)]) = (a.as_slice(), b.as_slice()) else { return false };
        let (min, max) = (*min as i128, *max as i128);
        let l = lo.map_or(min, |v| (v as i128).max(min));
        let h = hi.map_or(max, |v| (v as i128).min(max));
        (h - l) * 10 <= max - min
    }

    /// Tids (in tid order, without duplicates) of the tuples whose single
    /// integer index key is in `list`, or within `lo..=hi`.
    pub fn index_range_tids(&self, oid: Oid, index_no: usize, list: Option<&[i64]>, lo: Option<i64>, hi: Option<i64>) -> Result<Option<Vec<Tid>>> {
        use std::ops::Bound;
        let rel = self.rel(oid)?;
        let idx = &rel.heap.indexes[index_no];
        let mut tids: Vec<Tid> = Vec::new();
        match list {
            Some(list) => {
                for &v in list {
                    tids.extend_from_slice(idx.lookup(&Key(vec![Value::Int(v)])));
                }
            }
            None => {
                let b = |v: Option<i64>| v.map_or(Bound::Unbounded, |v| Bound::Included(Key(vec![Value::Int(v)])));
                if let (Some(l), Some(h)) = (lo, hi) {
                    if l > h {
                        return Ok(Some(Vec::new()));
                    }
                }
                for (_, t) in idx.map.range((b(lo), b(hi))) {
                    tids.extend_from_slice(t.as_slice());
                }
            }
        }
        tids.sort_unstable();
        tids.dedup();
        Ok(Some(tids))
    }

    /// The single-column index on integer column `col` usable for an ordered
    /// walk: (index number, whether it holds a NULL key, live tuple count).
    pub fn int_order_index(&self, oid: Oid, col: usize) -> Option<(usize, bool, usize)> {
        let rel = self.rel(oid).ok()?;
        if !matches!(rel.def.columns.get(col)?.ty, crate::types::DataType::Int2 | crate::types::DataType::Int4 | crate::types::DataType::Int8) {
            return None;
        }
        let ii = rel.heap.indexes.iter().position(|i| i.columns.len() == 1 && i.columns[0] == col)?;
        let has_null = rel.heap.indexes[ii].map.contains_key(&Key(vec![Value::Null]));
        Some((ii, has_null, rel.heap.tuples.len()))
    }

    /// Visible tuples of a single integer index in key order (descending
    /// when `desc`; NULL keys sort last ascending, first descending), with
    /// equal keys in tid order, like a stable sort of a sequential scan.
    /// `lo..=hi` limits the integer keys; NULL keys are skipped when a
    /// bound is given.
    pub fn index_ordered<'s>(
        &'s self,
        oid: Oid,
        index_no: usize,
        lo: Option<i64>,
        hi: Option<i64>,
        desc: bool,
        snap: &'s Snapshot,
    ) -> Result<Box<dyn Iterator<Item = (Tid, &'s [Value])> + 's>> {
        use std::ops::Bound;
        let rel = self.rel(oid)?;
        let idx = &rel.heap.indexes[index_no];
        if let (Some(l), Some(h)) = (lo, hi) {
            if l > h {
                return Ok(Box::new(std::iter::empty()));
            }
        }
        let b = |v: Option<i64>| v.map_or(Bound::Unbounded, |v| Bound::Included(Key(vec![Value::Int(v)])));
        // with a lower bound only, stop before the NULL keys
        let hi_b = match (lo, hi) {
            (Some(_), None) => Bound::Excluded(Key(vec![Value::Null])),
            _ => b(hi),
        };
        let range = idx.map.range((b(lo), hi_b));
        let keys: Box<dyn Iterator<Item = (&Key, &heap::TidList)>> = if desc { Box::new(range.rev()) } else { Box::new(range) };
        let clog = &self.clog;
        let tuples = &rel.heap.tuples;
        Ok(Box::new(keys.flat_map(move |(_, t)| {
            let s = t.as_slice();
            let sorted = s.is_sorted();
            let owned: Vec<Tid> = if sorted {
                Vec::new()
            } else {
                let mut v = s.to_vec();
                v.sort_unstable();
                v
            };
            (0..s.len()).filter_map(move |i| {
                let tid = if sorted { s[i] } else { owned[i] };
                let t = tuples.get(&tid)?;
                snap.visible(t, clog).then_some((tid, t.values.as_slice()))
            })
        })))
    }

    /// Visible tuples with the given tids (skipping any that are gone).
    pub fn fetch_visible<'a>(&'a self, oid: Oid, tids: &'a [Tid], snap: &'a Snapshot) -> Result<impl Iterator<Item = (Tid, &'a [Value])> + 'a> {
        let rel = self.rel(oid)?;
        let clog = &self.clog;
        Ok(tids.iter().filter_map(move |tid| {
            let t = rel.heap.tuples.get(tid)?;
            snap.visible(t, clog).then_some((*tid, t.values.as_slice()))
        }))
    }

    fn check_unique(&self, tx: &Transaction, oid: Oid, values: &[Value], skip: Option<Tid>) -> Result<()> {
        let rel = self.rel(oid)?;
        for (i, idx) in rel.def.indexes.iter().enumerate() {
            if !idx.unique {
                continue;
            }
            let key = rel.heap.indexes[i].key_of(values);
            if key.0.iter().any(|v| v.is_null()) {
                continue; // NULLs are distinct
            }
            for tid in rel.heap.indexes[i].lookup(&key) {
                if Some(*tid) == skip {
                    continue;
                }
                let t = &rel.heap.tuples[tid];
                match mvcc::live_or_pending(t, tx.xid, &self.clog) {
                    None => {}
                    Some(INVALID_XID) => {
                        let cols: Vec<&str> =
                            idx.columns.iter().map(|&c| rel.def.columns[c].name.as_str()).collect();
                        let vals: Vec<String> = key.0.iter().map(|v| v.to_text()).collect();
                        return Err(PgError::new(
                            "23505",
                            format!("duplicate key value violates unique constraint \"{}\"", idx.name),
                        )
                        .with_detail(format!(
                            "Key ({})=({}) already exists.",
                            cols.join(", "),
                            vals.join(", ")
                        )));
                    }
                    Some(xid) => return Err(PgError::wait_for(xid)),
                }
            }
        }
        Ok(())
    }

    fn check_not_null(def: &TableDef, values: &[Value]) -> Result<()> {
        for (c, v) in def.columns.iter().zip(values) {
            if c.not_null && v.is_null() {
                return Err(PgError::new(
                    "23502",
                    format!(
                        "null value in column \"{}\" of relation \"{}\" violates not-null constraint",
                        c.name, def.name
                    ),
                )
                .with_detail(format!("Failing row contains ({}).", row_description(def, values))));
            }
        }
        Ok(())
    }

    pub fn insert(&mut self, tx: &mut Transaction, oid: Oid, values: Vec<Value>) -> Result<Tid> {
        Self::check_not_null(&self.rel(oid)?.def, &values)?;
        self.check_unique(tx, oid, &values, None)?;
        let logged = self.wal.is_some();
        let rel = self.rel_mut(oid)?;
        let tid = rel.heap.alloc_tid();
        let redo = if logged { Some(values.clone()) } else { None };
        rel.heap.insert_tuple(tid, Tuple { xmin: tx.xid, xmax: INVALID_XID, cmin: tx.cid, cmax: 0, values });
        tx.undo.push(UndoOp::Insert { oid, tid });
        if let Some(values) = redo {
            tx.redo.push(WalOp::Insert { oid, tid, values });
        }
        tx.wrote = true;
        Ok(tid)
    }

    /// Mark a tuple deleted by `tx` (heap_delete). Handles write conflicts.
    pub fn delete(&mut self, tx: &mut Transaction, oid: Oid, tid: Tid) -> Result<()> {
        let status = {
            let rel = self.rel(oid)?;
            let t = rel.heap.tuples.get(&tid).ok_or_else(|| PgError::internal("tuple vanished"))?;
            if t.xmax == INVALID_XID || t.xmax == tx.xid {
                None
            } else {
                Some((t.xmax, self.clog.get(t.xmax)))
            }
        };
        match status {
            Some((x, TxStatus::InProgress)) => return Err(PgError::wait_for(x)),
            Some((_, TxStatus::Committed)) => return Err(PgError::retry()),
            _ => {}
        }
        let cid = tx.cid;
        let xid = tx.xid;
        let rel = self.rel_mut(oid)?;
        let t = rel.heap.tuples.get_mut(&tid).unwrap();
        if t.xmax == xid {
            // already deleted by this transaction in an earlier command
            return Ok(());
        }
        tx.undo.push(UndoOp::SetXmax { oid, tid, old_xmax: t.xmax, old_cmax: t.cmax });
        t.xmax = xid;
        t.cmax = cid;
        if self.wal.is_some() {
            tx.redo.push(WalOp::Delete { oid, tid });
        }
        tx.wrote = true;
        self.dead_tuples += 1;
        Ok(())
    }

    /// heap_update: delete the old version and insert the new one.
    pub fn update(&mut self, tx: &mut Transaction, oid: Oid, tid: Tid, values: Vec<Value>) -> Result<Tid> {
        Self::check_not_null(&self.rel(oid)?.def, &values)?;
        // Like a HOT update, a new version whose unique keys equal the old
        // version's cannot introduce a duplicate: the old version already
        // held those keys.
        let keys_unchanged = {
            let rel = self.rel(oid)?;
            let old = rel.heap.tuples.get(&tid).ok_or_else(|| PgError::internal("tuple vanished"))?;
            rel.def.indexes.iter().zip(&rel.heap.indexes).filter(|(d, _)| d.unique).all(|(_, idx)| {
                idx.columns.iter().all(|&c| old.values[c].sort_cmp(&values[c]) == std::cmp::Ordering::Equal)
            })
        };
        self.delete(tx, oid, tid)?;
        if !keys_unchanged {
            self.check_unique(tx, oid, &values, Some(tid))?;
        }
        let logged = self.wal.is_some();
        let rel = self.rel_mut(oid)?;
        let ntid = rel.heap.alloc_tid();
        let redo = if logged { Some(values.clone()) } else { None };
        rel.heap.insert_tuple(ntid, Tuple { xmin: tx.xid, xmax: INVALID_XID, cmin: tx.cid, cmax: 0, values });
        tx.undo.push(UndoOp::Insert { oid, tid: ntid });
        if let Some(values) = redo {
            tx.redo.push(WalOp::Insert { oid, tid: ntid, values });
        }
        Ok(ntid)
    }

    // ------------------------------------------------------------ DDL

    pub fn create_table(&mut self, tx: &mut Transaction, mut def: TableDef) -> Result<()> {
        if self.names.contains_key(&def.name) {
            return Err(PgError::new("42P07", format!("relation \"{}\" already exists", def.name)));
        }
        if def.oid == 0 {
            def.oid = self.alloc_oid();
        }
        let mut heap = Heap::default();
        for idx in &def.indexes {
            heap.add_index(idx.columns.clone());
        }
        self.names.insert(def.name.clone(), def.oid);
        tx.undo.push(UndoOp::CreateTable(def.oid));
        tx.redo.push(WalOp::CreateTable(def.clone()));
        self.relations.insert(def.oid, Relation { def, heap });
        tx.wrote = true;
        Ok(())
    }

    pub fn drop_table(&mut self, tx: &mut Transaction, oid: Oid) -> Result<()> {
        let rel = self.relations.remove(&oid).ok_or_else(|| PgError::internal("no such table"))?;
        self.names.remove(&rel.def.name);
        // drop owned sequences (serial columns)
        let prefix = format!("{}_", rel.def.name);
        let owned: Vec<String> = self
            .sequences
            .lock()
            .unwrap()
            .keys()
            .filter(|n| n.starts_with(&prefix) && n.ends_with("_seq"))
            .filter(|n| {
                rel.def.columns.iter().any(|c| {
                    c.default.as_deref() == Some(&format!("nextval('{n}')"))
                })
            })
            .cloned()
            .collect();
        for n in owned {
            if let Some(s) = self.sequences.lock().unwrap().remove(&n) {
                tx.undo.push(UndoOp::RestoreSequence(n.clone(), s));
                tx.redo.push(WalOp::DropSequence(n));
            }
        }
        tx.redo.push(WalOp::DropTable(oid));
        tx.undo.push(UndoOp::RestoreTable { def: rel.def, heap: rel.heap });
        tx.wrote = true;
        Ok(())
    }

    /// Replace a table's definition (ALTER TABLE / CREATE INDEX), optionally
    /// rewriting all tuple versions.
    pub fn alter_table(&mut self, tx: &mut Transaction, def: TableDef, rewrite: Rewrite) -> Result<()> {
        let oid = def.oid;
        let old = self.relations.remove(&oid).ok_or_else(|| PgError::internal("no such table"))?;
        if old.def.name != def.name && self.names.contains_key(&def.name) {
            let name = def.name.clone();
            self.relations.insert(oid, old);
            return Err(PgError::new("42P07", format!("relation \"{name}\" already exists")));
        }
        let mut heap = old.heap.clone();
        apply_rewrite(&mut heap, &rewrite);
        heap.indexes.clear();
        for idx in &def.indexes {
            heap.add_index(idx.columns.clone());
        }
        self.names.remove(&old.def.name);
        self.names.insert(def.name.clone(), oid);
        tx.undo.push(UndoOp::RestoreTable { def: old.def, heap: old.heap });
        tx.redo.push(WalOp::AlterTable { def: def.clone(), rewrite });
        self.relations.insert(oid, Relation { def, heap });
        tx.wrote = true;
        Ok(())
    }

    /// Verify a new unique index can be built (no duplicate live keys).
    pub fn check_unique_buildable(&self, oid: Oid, cols: &[usize], name: &str) -> Result<()> {
        let rel = self.rel(oid)?;
        let mut seen: BTreeMap<Key, ()> = BTreeMap::new();
        for t in rel.heap.tuples.values() {
            if mvcc::dead_for_all(t, &self.clog) {
                continue;
            }
            let k = Key(cols.iter().map(|&c| t.values[c].clone()).collect());
            if k.0.iter().any(|v| v.is_null()) {
                continue;
            }
            if seen.insert(k.clone(), ()).is_some() {
                let names: Vec<&str> = cols.iter().map(|&c| rel.def.columns[c].name.as_str()).collect();
                let vals: Vec<String> = k.0.iter().map(|v| v.to_text()).collect();
                return Err(PgError::new("23505", format!("could not create unique index \"{name}\""))
                    .with_detail(format!("Key ({})=({}) is duplicated.", names.join(", "), vals.join(", "))));
            }
        }
        Ok(())
    }

    pub fn truncate(&mut self, tx: &mut Transaction, oid: Oid) -> Result<()> {
        let rel = self.rel_mut(oid)?;
        let mut new_heap = Heap::default();
        for idx in &rel.def.indexes {
            new_heap.add_index(idx.columns.clone());
        }
        new_heap.next_tid = rel.heap.next_tid;
        let old_heap = std::mem::replace(&mut rel.heap, new_heap);
        let def = rel.def.clone();
        tx.undo.push(UndoOp::RestoreTable { def, heap: old_heap });
        tx.redo.push(WalOp::Truncate(oid));
        tx.wrote = true;
        Ok(())
    }

    pub fn create_sequence(&mut self, tx: &mut Transaction, name: &str) -> Result<()> {
        if self.sequences.lock().unwrap().contains_key(name) || self.names.contains_key(name) {
            return Err(PgError::new("42P07", format!("relation \"{name}\" already exists")));
        }
        self.sequences.lock().unwrap().insert(name.to_string(), Sequence { last_value: 1, is_called: false });
        tx.undo.push(UndoOp::DropSequence(name.to_string()));
        tx.touched_sequences.insert(name.to_string());
        Ok(())
    }

    pub fn nextval(&self, tx: &mut Transaction, name: &str) -> Result<i64> {
        let mut seqs = self.sequences.lock().unwrap();
        let s = seqs
            .get_mut(name)
            .ok_or_else(|| PgError::new("42P01", format!("relation \"{name}\" does not exist")))?;
        if s.is_called {
            s.last_value += 1;
        } else {
            s.is_called = true;
        }
        tx.touched_sequences.insert(name.to_string());
        tx.currvals.insert(name.to_string(), s.last_value);
        Ok(s.last_value)
    }

    pub fn setval(&self, tx: &mut Transaction, name: &str, v: i64, is_called: bool) -> Result<i64> {
        let mut seqs = self.sequences.lock().unwrap();
        let s = seqs
            .get_mut(name)
            .ok_or_else(|| PgError::new("42P01", format!("relation \"{name}\" does not exist")))?;
        s.last_value = v;
        s.is_called = is_called;
        tx.touched_sequences.insert(name.to_string());
        Ok(v)
    }

    // ------------------------------------------------------------ maintenance

    /// Remove tuple versions that are dead for every transaction.
    /// Only safe when no transaction is running.
    pub fn vacuum(&mut self) {
        if !self.active.is_empty() {
            return;
        }
        for rel in self.relations.values_mut() {
            let dead: Vec<Tid> = rel
                .heap
                .tuples
                .iter()
                .filter(|(_, t)| mvcc::dead_for_all(t, &self.clog))
                .map(|(tid, _)| tid)
                .collect();
            rel.heap.remove_tuples(&dead);
            // freeze survivors
            for t in rel.heap.tuples.values_mut() {
                t.xmin = FROZEN_XID;
                t.xmax = INVALID_XID;
            }
            // Without a WAL nothing refers to tids once every transaction
            // has ended, so the empty slots can be reclaimed here; with a
            // WAL this is done at checkpoint.
            if self.data_dir.is_none() && rel.heap.tuples.holes() > rel.heap.tuples.len() + 1024 {
                rel.heap.compact();
            }
        }
        self.clog.forget_all_finished();
        self.dead_tuples = 0;
    }

    /// Write a consistent image of the database and truncate the WAL.
    pub fn checkpoint(&mut self) -> Result<()> {
        let Some(dir) = self.data_dir.clone() else {
            return Ok(());
        };
        if !self.active.is_empty() {
            return Err(PgError::new("55000", "cannot checkpoint while transactions are running"));
        }
        self.vacuum();
        // The image is written with tids renumbered 0..n (reclaiming the
        // slots of removed versions); the in-memory heaps are renumbered the
        // same way once the new control file is in place.
        let generation = self.checkpoint_gen + 1;
        let base = dir.join("base").join(generation.to_string());
        fs::create_dir_all(&base)?;
        for rel in self.relations.values() {
            Heap::write_file(
                &base.join(rel.def.oid.to_string()),
                rel.heap.tuples.values().enumerate().map(|(i, t)| (i as Tid, t.values.as_slice())),
            )?;
        }
        sync_dir(&base)?;
        // control file: magic, version, generation, redo lsn, next oid, catalog, sequences
        let mut e = Enc::new();
        e.buf.extend_from_slice(MAGIC);
        e.u32(FORMAT_VERSION);
        e.u64(generation);
        e.u64(self.next_lsn - 1);
        e.u32(self.next_oid);
        let mut rels: Vec<&Relation> = self.relations.values().collect();
        rels.sort_by_key(|r| r.def.oid);
        e.u32(rels.len() as u32);
        for r in rels {
            r.def.encode(&mut e);
            e.u64(r.heap.tuples.len() as u64);
        }
        e.u32(self.sequences.lock().unwrap().len() as u32);
        for (n, s) in self.sequences.lock().unwrap().iter() {
            e.str(n);
            e.i64(s.last_value);
            e.u8(s.is_called as u8);
        }
        let crc = crc32(&e.buf);
        e.u32(crc);
        let tmp = dir.join(format!("{CONTROL_FILE}.tmp"));
        {
            let mut f = File::create(&tmp)?;
            f.write_all(&e.buf)?;
            f.sync_all()?;
        }
        fs::rename(&tmp, dir.join(CONTROL_FILE))?;
        // WAL records from here on must use the tids of the new image
        for rel in self.relations.values_mut() {
            if rel.heap.tuples.holes() > 0 || rel.heap.next_tid != rel.heap.tuples.len() as Tid {
                rel.heap.compact();
            }
        }
        sync_dir(&dir)?;
        self.checkpoint_gen = generation;
        // Everything up to next_lsn-1 is now in the checkpoint.
        if let Some(w) = self.wal.as_mut() {
            w.set_len(0)?;
            w.sync_all()?;
        } else {
            let _ = File::create(dir.join(WAL_FILE));
        }
        self.wal_size = 0;
        // remove older generations
        if let Ok(entries) = fs::read_dir(dir.join("base")) {
            for ent in entries.flatten() {
                if ent.file_name() != generation.to_string().as_str() {
                    let _ = fs::remove_dir_all(ent.path());
                }
            }
        }
        Ok(())
    }

    fn load_checkpoint(&mut self, control: &Path) -> Result<u64> {
        let data = fs::read(control)?;
        if data.len() < 8 || &data[..4] != MAGIC {
            return Err(PgError::new("XX001", "invalid control file"));
        }
        let (body, crc) = data.split_at(data.len() - 4);
        if crc32(body) != u32::from_le_bytes(crc.try_into().unwrap()) {
            return Err(PgError::new("XX001", "incorrect checksum in control file"));
        }
        let mut d = Dec::new(&body[4..]);
        let version = d.u32()?;
        if version != FORMAT_VERSION {
            return Err(PgError::new("XX001", format!("unsupported data format version {version}")));
        }
        let generation = d.u64()?;
        let redo_lsn = d.u64()?;
        self.next_oid = d.u32()?;
        let base = self.data_dir.as_ref().unwrap().join("base").join(generation.to_string());
        let n = d.u32()?;
        for _ in 0..n {
            let def = TableDef::decode(&mut d)?;
            let next_tid = d.u64()?;
            let mut heap = Heap::default();
            for idx in &def.indexes {
                heap.indexes.push(heap::BTreeIndex { columns: idx.columns.clone(), map: BTreeMap::new() });
            }
            for (tid, values) in Heap::read_file(&base.join(def.oid.to_string()))? {
                heap.insert_tuple(tid, frozen(values));
            }
            heap.next_tid = heap.next_tid.max(next_tid);
            self.names.insert(def.name.clone(), def.oid);
            self.relations.insert(def.oid, Relation { def, heap });
        }
        let ns = d.u32()?;
        for _ in 0..ns {
            let name = d.str()?;
            let last_value = d.i64()?;
            let is_called = d.u8()? != 0;
            self.sequences.lock().unwrap().insert(name, Sequence { last_value, is_called });
        }
        self.checkpoint_gen = generation;
        Ok(redo_lsn)
    }

    // ------------------------------------------------------------ WAL

    /// Append a WAL record (not yet flushed); returns its flush ticket.
    fn write_wal(&mut self, ops: &[WalOp]) -> Result<Option<(Arc<WalFlusher>, u64)>> {
        let (Some(wal), Some(f)) = (self.wal.as_mut(), self.flusher.as_ref()) else {
            return Ok(None);
        };
        let mut e = Enc::new();
        e.u64(self.next_lsn);
        e.u32(ops.len() as u32);
        for op in ops {
            encode_op(&mut e, op);
        }
        let mut rec = Vec::with_capacity(e.buf.len() + 8);
        rec.extend_from_slice(&(e.buf.len() as u32).to_le_bytes());
        rec.extend_from_slice(&crc32(&e.buf).to_le_bytes());
        rec.extend_from_slice(&e.buf);
        wal.write_all(&rec)?;
        self.wal_size += rec.len() as u64;
        self.next_lsn += 1;
        let seq = f.written.fetch_add(1, AtomicOrdering::SeqCst) + 1;
        Ok(Some((f.clone(), seq)))
    }

    fn replay_wal(&mut self, redo_lsn: u64) -> Result<usize> {
        let path = self.data_dir.as_ref().unwrap().join(WAL_FILE);
        let mut data = Vec::new();
        match File::open(&path) {
            Ok(mut f) => {
                f.read_to_end(&mut data)?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e.into()),
        }
        let mut pos = 0;
        let mut replayed = 0;
        let mut valid_end = 0;
        while pos + 8 <= data.len() {
            let len = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
            let crc = u32::from_le_bytes(data[pos + 4..pos + 8].try_into().unwrap());
            if pos + 8 + len > data.len() {
                break; // torn write at the end: the xact never committed
            }
            let body = &data[pos + 8..pos + 8 + len];
            if crc32(body) != crc {
                break;
            }
            let mut d = Dec::new(body);
            let lsn = d.u64()?;
            let n = d.u32()?;
            let mut ops = Vec::with_capacity(n as usize);
            for _ in 0..n {
                ops.push(decode_op(&mut d)?);
            }
            if lsn > redo_lsn {
                for op in ops {
                    self.redo(op);
                }
                replayed += 1;
            }
            self.next_lsn = self.next_lsn.max(lsn + 1);
            pos += 8 + len;
            valid_end = pos;
        }
        if valid_end < data.len() {
            // discard the torn tail so later appends start at a record boundary
            let f = OpenOptions::new().write(true).open(&path)?;
            f.set_len(valid_end as u64)?;
            f.sync_all()?;
        }
        Ok(replayed)
    }

    fn redo(&mut self, op: WalOp) {
        match op {
            WalOp::Insert { oid, tid, values } => {
                if let Some(r) = self.relations.get_mut(&oid) {
                    r.heap.remove_tuple(tid);
                    r.heap.insert_tuple(tid, frozen(values));
                }
            }
            WalOp::Delete { oid, tid } => {
                if let Some(r) = self.relations.get_mut(&oid) {
                    r.heap.remove_tuple(tid);
                }
            }
            WalOp::CreateTable(def) => {
                let mut heap = Heap::default();
                for idx in &def.indexes {
                    heap.add_index(idx.columns.clone());
                }
                self.next_oid = self.next_oid.max(def.oid + 1);
                for i in &def.indexes {
                    self.next_oid = self.next_oid.max(i.oid + 1);
                }
                self.names.insert(def.name.clone(), def.oid);
                self.relations.insert(def.oid, Relation { def, heap });
            }
            WalOp::DropTable(oid) => {
                if let Some(r) = self.relations.remove(&oid) {
                    self.names.remove(&r.def.name);
                }
            }
            WalOp::AlterTable { def, rewrite } => {
                if let Some(mut r) = self.relations.remove(&def.oid) {
                    self.names.remove(&r.def.name);
                    apply_rewrite(&mut r.heap, &rewrite);
                    r.heap.indexes.clear();
                    for idx in &def.indexes {
                        r.heap.add_index(idx.columns.clone());
                        self.next_oid = self.next_oid.max(idx.oid + 1);
                    }
                    self.names.insert(def.name.clone(), def.oid);
                    r.def = def;
                    self.relations.insert(r.def.oid, r);
                }
            }
            WalOp::Truncate(oid) => {
                if let Some(r) = self.relations.get_mut(&oid) {
                    let next = r.heap.next_tid;
                    let mut h = Heap::default();
                    for idx in &r.def.indexes {
                        h.add_index(idx.columns.clone());
                    }
                    h.next_tid = next;
                    r.heap = h;
                }
            }
            WalOp::SetSequence { name, last_value, is_called } => {
                self.sequences.lock().unwrap().insert(name, Sequence { last_value, is_called });
            }
            WalOp::DropSequence(name) => {
                self.sequences.lock().unwrap().remove(&name);
            }
        }
    }

    pub fn new_index_def(&mut self, name: String, columns: Vec<usize>, unique: bool, primary: bool, constraint: bool) -> IndexDef {
        IndexDef { oid: self.alloc_oid(), name, columns, unique, primary, constraint }
    }
}

fn frozen(values: Vec<Value>) -> Tuple {
    Tuple { xmin: FROZEN_XID, xmax: INVALID_XID, cmin: 0, cmax: 0, values }
}

fn apply_rewrite(heap: &mut Heap, rw: &Rewrite) {
    match rw {
        Rewrite::None => {}
        Rewrite::AddColumn(v) => {
            for t in heap.tuples.values_mut() {
                t.values.push(v.clone());
            }
        }
        Rewrite::DropColumn(i) => {
            for t in heap.tuples.values_mut() {
                if *i < t.values.len() {
                    t.values.remove(*i);
                }
            }
        }
    }
}

fn sync_dir(dir: &Path) -> Result<()> {
    // fsync on a directory makes renames durable (no-op where unsupported)
    if let Ok(f) = File::open(dir) {
        let _ = f.sync_all();
    }
    Ok(())
}

fn encode_op(e: &mut Enc, op: &WalOp) {
    match op {
        WalOp::Insert { oid, tid, values } => {
            e.u8(1);
            e.u32(*oid);
            e.u64(*tid);
            e.values(values);
        }
        WalOp::Delete { oid, tid } => {
            e.u8(2);
            e.u32(*oid);
            e.u64(*tid);
        }
        WalOp::CreateTable(def) => {
            e.u8(3);
            def.encode(e);
        }
        WalOp::DropTable(oid) => {
            e.u8(4);
            e.u32(*oid);
        }
        WalOp::AlterTable { def, rewrite } => {
            e.u8(5);
            def.encode(e);
            match rewrite {
                Rewrite::None => e.u8(0),
                Rewrite::AddColumn(v) => {
                    e.u8(1);
                    e.value(v);
                }
                Rewrite::DropColumn(i) => {
                    e.u8(2);
                    e.u32(*i as u32);
                }
            }
        }
        WalOp::Truncate(oid) => {
            e.u8(6);
            e.u32(*oid);
        }
        WalOp::SetSequence { name, last_value, is_called } => {
            e.u8(7);
            e.str(name);
            e.i64(*last_value);
            e.u8(*is_called as u8);
        }
        WalOp::DropSequence(name) => {
            e.u8(8);
            e.str(name);
        }
    }
}

fn decode_op(d: &mut Dec) -> Result<WalOp> {
    Ok(match d.u8()? {
        1 => WalOp::Insert { oid: d.u32()?, tid: d.u64()?, values: d.values()? },
        2 => WalOp::Delete { oid: d.u32()?, tid: d.u64()? },
        3 => WalOp::CreateTable(TableDef::decode(d)?),
        4 => WalOp::DropTable(d.u32()?),
        5 => {
            let def = TableDef::decode(d)?;
            let rewrite = match d.u8()? {
                0 => Rewrite::None,
                1 => Rewrite::AddColumn(d.value()?),
                2 => Rewrite::DropColumn(d.u32()? as usize),
                _ => return Err(PgError::new("XX001", "invalid WAL record")),
            };
            WalOp::AlterTable { def, rewrite }
        }
        6 => WalOp::Truncate(d.u32()?),
        7 => WalOp::SetSequence { name: d.str()?, last_value: d.i64()?, is_called: d.u8()? != 0 },
        8 => WalOp::DropSequence(d.str()?),
        _ => return Err(PgError::new("XX001", "invalid WAL record")),
    })
}

/// Make a column definition (helper for executor / tests).
pub fn column(name: &str, ty: crate::types::DataType) -> Column {
    Column { name: name.into(), ty, not_null: false, default: None }
}

/// ExecBuildSlotValueDescription(): values as text, each clipped to 64 characters.
pub fn row_description(def: &TableDef, values: &[Value]) -> String {
    def.columns
        .iter()
        .zip(values)
        .map(|(c, v)| {
            if v.is_null() {
                "null".to_string()
            } else {
                let t = v.to_text_typed(c.ty);
                if t.chars().count() > 64 {
                    format!("{}...", t.chars().take(64).collect::<String>())
                } else {
                    t
                }
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}
