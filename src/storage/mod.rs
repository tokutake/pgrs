//! Storage manager: catalog, heaps, MVCC, write-ahead log and checkpoints.
//!
//! Durability model (a simplified version of PostgreSQL's):
//!  * Every committed transaction appends one WAL record (its redo ops),
//!    which is durable before the commit is acknowledged (see `wal`).
//!  * A checkpoint writes the heaps as 8 KiB pages, one segment per range
//!    of tids, into a fresh generation (`base/<gen>-<id>/<oid>`, `<oid>.1`,
//!    `<oid>.2`, ...), then creates the control record `control/<gen>`
//!    that lists the segments and the last WAL LSN it covers. Ranges that
//!    did not change keep the objects of earlier generations.
//!  * Recovery loads the newest checkpoint and replays WAL records after it.
//!
//! The data lives in a `BlobStore`: a local directory (the WAL is then an
//! append-only file) or an object store shared by several servers. With an
//! object store, one server is the primary and any number of read-only
//! replicas follow its WAL (`fetch_replica_update`). WAL objects and
//! control records are create-only, so a second primary cannot overwrite
//! the first one's history: whichever loses the race is "fenced" and stops
//! writing.

pub mod blob;
pub mod catalog;
pub mod codec;
pub mod heap;
pub mod mvcc;
pub mod par;
pub mod rmlock;
#[cfg(feature = "s3")]
pub mod s3;
pub mod wal;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::OpenOptions;
use std::path::Path;
use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use blob::{delete_many, get_many, put_many, put_new_checked, BlobStore, FsStore};
use wal::{fenced_error, parse_frames, wal_key, wal_key_lsn, Segment, WalFlusher, WalSink, WAL_PREFIX};

use catalog::{Column, IndexDef, Oid, TableDef, FIRST_NORMAL_OID};
use codec::{crc32, Dec, Enc};
use heap::{Heap, Key, Tid, Tuple};
use mvcc::{Cid, Clog, Snapshot, TxStatus, Xid, FIRST_NORMAL_XID, FROZEN_XID, INVALID_XID};

use crate::error::{PgError, Result};
use crate::types::Value;

/// Control file of data directories written before control records were
/// versioned (format 1); still read, replaced by the next checkpoint.
const LEGACY_CONTROL: &str = "pg_control";
const CONTROL_PREFIX: &str = "control/";
/// A copy of the newest control record under a fixed name, so a new
/// replica finds the checkpoint with one GET instead of a LIST and a GET
/// (one round trip less before it can start fetching heaps). It is only a
/// hint: overwritten after each checkpoint is created, used only to start a
/// new replica, and if it is stale enough that its heaps or WAL are gone the
/// load fails and is retried from the listing.
const CONTROL_HINT: &str = "control-latest";
const BASE_PREFIX: &str = "base/";
/// The WAL file of a local data directory.
const WAL_FILE: &str = "pg_wal";
const MAGIC: &[u8; 4] = b"PGRS";
/// 3: a heap image may be split into several segment objects.
/// 4: images keep the tuple ids of memory (holes included) unless the
///    checkpoint renumbered them, which bumps the "tid epoch"; each table
///    also records its number of live tuples.
/// 5: (same layout) the WAL of an object store has a mark record right
///    after each checkpoint and where a new primary takes over, so replicas
///    can follow the WAL object by object without listing the store.
///    Servers that do not write marks cannot open such data.
/// 6: each table lists its segment objects by key. A segment holds one
///    range of tids, and a checkpoint names the objects of earlier ones for
///    ranges that did not change, so it writes only what changed.
const FORMAT_VERSION: u32 = 6;
/// A checkpoint encodes each heap in pieces of this many tuples, in
/// parallel, ...
const SEGMENT_TUPLES: usize = heap::RANGE_TIDS;
/// ... and stores pieces larger than this as several objects, so a new
/// server fetches and decodes one table with many requests and threads at
/// once (object stores serve parallel GETs much faster than one long one).
const SEGMENT_BYTES: usize = 8 * 1024 * 1024;
/// Checkpoint once the WAL grows beyond this size (and no xact is running).
const CHECKPOINT_WAL_SIZE: u64 = 16 * 1024 * 1024;
/// ... or once there are this many WAL objects (each is one GET at startup).
const CHECKPOINT_WAL_SEGMENTS: usize = 500;

/// Object holding segment `n` of a heap image (segment 0 keeps the name of
/// the single-object images of format 2; later ones are `<oid>.<n>`, like
/// PostgreSQL's segment files).
fn segment_key(base: &str, oid: Oid, n: usize) -> String {
    if n == 0 { format!("{base}/{oid}") } else { format!("{base}/{oid}.{n}") }
}

fn control_key(generation: u64) -> String {
    format!("{CONTROL_PREFIX}{generation:020}")
}

/// Generation of a `base/<gen>[-<id>]/<oid>` key.
fn base_key_generation(key: &str) -> Option<u64> {
    key.strip_prefix(BASE_PREFIX)?.split('/').next()?.split('-').next()?.parse().ok()
}

/// A per-checkpoint id, so two servers racing to write the same generation
/// never write to the same heap objects.
fn unique_id() -> u64 {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let mut x = t ^ ((std::process::id() as u64) << 32) ^ n.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    // splitmix64 finaliser
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

pub fn read_only_error(what: &str) -> PgError {
    PgError::new("25006", format!("cannot execute {what} in a read-only transaction"))
}

/// A decoded checkpoint control record.
struct Control {
    generation: u64,
    data: Vec<u8>,
}

/// WAL read back from the store.
struct WalRead {
    /// Records after the requested LSN, in order.
    records: Vec<(u64, Vec<WalOp>)>,
    /// Objects seen (object stores).
    segments: Vec<Segment>,
    /// Valid length of the WAL file (local directories).
    file_len: u64,
    /// The LSN the WAL was read after.
    redo_lsn: u64,
}

/// What a replica has to do to catch up with the primary.
pub enum ReplicaUpdate {
    /// Nothing new.
    None,
    /// Apply these WAL records; the newest checkpoint is `generation` (None:
    /// whatever the marks among the records say).
    /// When they cross into a newer checkpoint (one that kept the tuple
    /// ids), `checkpoint` describes it so the replica can verify that it
    /// reached the same state.
    Apply { records: Vec<(u64, Vec<WalOp>)>, generation: Option<u64>, checkpoint: Option<Box<CheckpointInfo>> },
    /// The replica fell behind a checkpoint: replace it with a fresh copy.
    Reload(Box<Storage>),
}

/// Where a replica is (taken under the lock, used without it).
pub struct ReplicaPosition {
    store: Arc<dyn BlobStore>,
    generation: u64,
    tid_epoch: u64,
    applied_lsn: u64,
    /// The primary writes mark records (format 5).
    marks: bool,
}

impl ReplicaPosition {
    pub fn store(&self) -> &Arc<dyn BlobStore> {
        &self.store
    }
}

/// What a control record says, short of the heap images.
pub struct CheckpointInfo {
    generation: u64,
    redo_lsn: u64,
    next_oid: Oid,
    /// Changes whenever a checkpoint renumbers tuple ids (format 4).
    tid_epoch: Option<u64>,
    /// The primary writes mark records to the WAL (format 5).
    marks: bool,
    /// Each segment holds one range of tids (format 6).
    ranged: bool,
    /// Per table: definition, next tid, segment objects (format 6 names
    /// them, as a checkpoint may keep objects of an earlier one), live
    /// tuples (format 4).
    tables: Vec<(TableDef, u64, Vec<String>, Option<u64>)>,
    sequences: Vec<(String, Sequence)>,
}

impl CheckpointInfo {
    fn parse(control: &Control) -> Result<CheckpointInfo> {
        let data = &control.data;
        if data.len() < 12 || &data[..4] != MAGIC {
            return Err(PgError::new("XX001", "invalid control file"));
        }
        let (body, crc) = data.split_at(data.len() - 4);
        if crc32(body) != u32::from_le_bytes(crc.try_into().unwrap()) {
            return Err(PgError::new("XX001", "incorrect checksum in control file"));
        }
        let mut d = Dec::new(&body[4..]);
        let version = d.u32()?;
        if !(1..=FORMAT_VERSION).contains(&version) {
            return Err(PgError::new("XX001", format!("unsupported data format version {version}")));
        }
        let _generation = d.u64()?;
        let redo_lsn = d.u64()?;
        let next_oid = d.u32()?;
        let base = if version >= 2 { d.str()? } else { format!("{BASE_PREFIX}{}", control.generation) };
        let tid_epoch = if version >= 4 { Some(d.u64()?) } else { None };
        let n = d.u32()?;
        let mut tables = Vec::with_capacity(n as usize);
        for _ in 0..n {
            let def = TableDef::decode(&mut d)?;
            let next_tid = d.u64()?;
            let segments = if version >= 3 { d.u32()? as usize } else { 1 };
            let live = if version >= 4 { Some(d.u64()?) } else { None };
            let keys = if version >= 6 {
                (0..segments).map(|_| d.str()).collect::<Result<Vec<_>>>()?
            } else {
                (0..segments).map(|n| segment_key(&base, def.oid, n)).collect()
            };
            tables.push((def, next_tid, keys, live));
        }
        let ns = d.u32()?;
        let mut sequences = Vec::with_capacity(ns as usize);
        for _ in 0..ns {
            let name = d.str()?;
            let last_value = d.i64()?;
            let is_called = d.u8()? != 0;
            sequences.push((name, Sequence { last_value, is_called }));
        }
        Ok(CheckpointInfo { generation: control.generation, redo_lsn, next_oid, tid_epoch, marks: version >= 5, ranged: version >= 6, tables, sequences })
    }
}

/// A replica that has no known tid epoch (it was a primary): it reloads at
/// the next checkpoint, as before format 4.
const UNKNOWN_EPOCH: u64 = u64::MAX;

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
    /// Changes nothing. Written (object stores) right after each checkpoint
    /// and when a new primary takes over: the checkpoint generation, the
    /// tid epoch, and per table (by OID) its number of columns, indexes and
    /// tuples at this point. A replica that reads the WAL in order meets it
    /// before any record that uses renumbered tuple ids, checks that it
    /// holds the same, and otherwise reloads.
    Mark { generation: u64, tid_epoch: u64, tables: Vec<(Oid, u32, u32, u64)> },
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
            repeatable: false,
            iso_snap: None,
            locked: Vec::new(),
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
    /// REPEATABLE READ / SERIALIZABLE: one snapshot for the whole transaction.
    pub repeatable: bool,
    pub iso_snap: Option<(Xid, Vec<Xid>)>,
    /// Rows locked by SELECT ... FOR UPDATE.
    pub locked: Vec<(Oid, Tid)>,
}

/// `cmax` of a tuple that is only row-locked (not deleted) by its `xmax`.
pub const LOCK_CMAX: Cid = Cid::MAX;

/// A table: its definition and its heap.
///
/// The definition only changes under exclusive access to the whole
/// `Storage` (DDL). The heap is guarded by the table's own lock: statements
/// that only hold the storage lock in shared mode take the table locks
/// they need first (`Storage::lock_tables`), shared to read, exclusive to
/// change tuples. Readers on other tables, and writers on other tables,
/// run in parallel.
pub struct Relation {
    pub def: TableDef,
    /// A plain `RwLock`: tables are written often (every row change takes
    /// it exclusively), where it is cheaper than `rmlock::RmLock`.
    lock: RwLock<()>,
    heap: UnsafeCell<Heap>,
}

// SAFETY: the heap is only reached through `heap()` while the table lock
// (or exclusive access to the storage) is held, and only changed through
// `heap_mut()` (exclusive access) or `heap_locked()` with the table's
// exclusive lock.
unsafe impl Sync for Relation {}

impl Relation {
    fn new(def: TableDef, heap: Heap) -> Relation {
        Relation { def, lock: RwLock::new(()), heap: UnsafeCell::new(heap) }
    }

    /// The heap, for reading. Callers hold this table's lock in some mode,
    /// or exclusive access to the storage.
    #[inline]
    pub fn heap(&self) -> &Heap {
        // SAFETY: see the type's comment
        unsafe { &*self.heap.get() }
    }

    pub fn heap_mut(&mut self) -> &mut Heap {
        self.heap.get_mut()
    }

    /// The heap, for changing tuples, under this table's exclusive lock.
    #[allow(clippy::mut_from_ref)]
    fn heap_locked<'a>(&'a self, locks: &TableLocks<'_>) -> Result<&'a mut Heap> {
        if !locks.writes(self.def.oid) {
            return Err(PgError::internal(format!("table \"{}\" is not locked for writing", self.def.name)));
        }
        // SAFETY: we hold the exclusive table lock, and the callers keep no
        // other reference to this heap while changing it
        Ok(unsafe { &mut *self.heap.get() })
    }

    fn into_parts(self) -> (TableDef, Heap) {
        (self.def, self.heap.into_inner())
    }

    /// Whether some statement holds this table's lock (debug checks).
    fn is_locked(&self) -> bool {
        self.lock.try_write().is_err()
    }
}

enum TableGuard<'a> {
    Read(#[allow(dead_code)] RwLockReadGuard<'a, ()>),
    Write(#[allow(dead_code)] RwLockWriteGuard<'a, ()>),
}

/// Table locks held by one statement, released when dropped.
pub struct TableLocks<'a> {
    held: Vec<(Oid, TableGuard<'a>)>,
}

thread_local! {
    /// Table locks held by statements on this thread (debug checks).
    static LOCKS_HELD: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Drop for TableLocks<'_> {
    fn drop(&mut self) {
        let n = self.held.len();
        LOCKS_HELD.with(|h| h.set(h.get() - n));
    }
}

impl TableLocks<'_> {
    pub fn writes(&self, oid: Oid) -> bool {
        self.held.iter().any(|(o, g)| *o == oid && matches!(g, TableGuard::Write(_)))
    }

    pub fn holds(&self, oid: Oid) -> bool {
        self.held.iter().any(|(o, _)| *o == oid)
    }
}

/// Transaction bookkeeping shared by all sessions (ProcArray).
#[derive(Default)]
struct XactState {
    next_xid: Xid,
    active: HashSet<Xid>,
    waiting: HashMap<Xid, Xid>,
}

pub struct Storage {
    store: Option<Arc<dyn BlobStore>>,
    relations: HashMap<Oid, Relation>,
    names: HashMap<String, Oid>,
    pub sequences: std::sync::Mutex<BTreeMap<String, Sequence>>,
    next_oid: Oid,
    /// Snapshots read it in shared mode; begin and end take it exclusively.
    xact: RwLock<XactState>,
    pub clog: Clog,
    /// Present on a primary with durable storage.
    flusher: Option<Arc<WalFlusher>>,
    wal_size: AtomicU64,
    /// Last WAL record reflected in memory (recovery / replica position).
    /// Atomic (like `checkpoint_gen` and `wal_marks`) because a replica
    /// applies row changes under shared access (`apply_replica_rows`);
    /// only its one following thread changes them that way.
    applied_lsn: AtomicU64,
    checkpoint_gen: AtomicU64,
    /// Bumped by a checkpoint that renumbers tuple ids.
    tid_epoch: u64,
    /// The WAL followed has mark records (see `WalOp::Mark`).
    wal_marks: AtomicBool,
    dead_tuples: AtomicUsize,
    /// A replica (or a primary that was superseded): no writes.
    read_only: bool,
    /// Per table, the segment objects of the newest checkpoint by tid
    /// range, with a keyed hash of their bytes (primaries only; a table
    /// without an entry is written whole). Ranges whose tuples did not
    /// change since (`TupleMap::range_dirty`) are neither encoded nor
    /// written again: the next checkpoint names these objects, so its cost
    /// follows what changed rather than the size of the database.
    segment_objects: HashMap<Oid, RangeObjects>,
    segment_hasher: SegmentHasher,
    /// Checkpoint cleanups still running in the background (see
    /// `CheckpointCleanup`).
    cleanups: std::sync::Mutex<Vec<std::thread::JoinHandle<()>>>,
    /// Serializes cleanups and remembers the newest generation whose
    /// control record copy was written, so a late cleanup never puts an
    /// older copy over a newer one.
    hinted: Arc<std::sync::Mutex<u64>>,
}

impl Drop for Storage {
    fn drop(&mut self) {
        self.wait_for_cleanups();
    }
}

/// What is left to do once a checkpoint's control record exists: write the
/// copy new replicas read first, and delete what no checkpoint needs any
/// more (the WAL the previous checkpoint covered, older control records,
/// heap objects no longer named). None of it is needed for the checkpoint
/// to be valid and none of it changes memory, so it runs after the storage
/// is released, with the deletes in parallel; over an object store each is
/// a round trip (the WAL of one checkpoint alone is up to 500 objects), and
/// they used to run one by one while every commit waited.
///
/// Running late is safe: deletes only touch generations older than this
/// checkpoint, and a later checkpoint only names objects this one names
/// (or its own), so nothing deleted here can be needed again.
#[must_use = "a checkpoint's cleanup must be run"]
pub struct CheckpointCleanup {
    store: Arc<dyn BlobStore>,
    flusher: Arc<WalFlusher>,
    hinted: Arc<std::sync::Mutex<u64>>,
    generation: u64,
    control: Vec<u8>,
    wal: Vec<Segment>,
    referenced: HashSet<String>,
}

impl CheckpointCleanup {
    pub fn run(self) {
        let mut hinted = self.hinted.lock().unwrap_or_else(|p| p.into_inner());
        if *hinted < self.generation {
            // best effort: without it new replicas list the control records
            if self.store.put(CONTROL_HINT, &self.control).is_ok() {
                *hinted = self.generation;
            }
        }
        let keys: Vec<String> = self.wal.iter().map(|s| s.key.clone()).collect();
        let failed = delete_many(self.store.as_ref(), &keys);
        if !failed.is_empty() {
            self.flusher.retain_again(failed.into_iter().map(|i| self.wal[i].clone()).collect());
        }
        // Older generations are no longer needed. (A replica still loading
        // one notices the missing objects and starts over.) What fails here
        // is found again by the next checkpoint's listing.
        let generation = self.generation;
        if let Ok(keys) = self.store.list(CONTROL_PREFIX) {
            let old: Vec<String> = keys
                .into_iter()
                .filter(|k| k.strip_prefix(CONTROL_PREFIX).and_then(|g| g.parse::<u64>().ok()).is_some_and(|g| g < generation))
                .collect();
            delete_many(self.store.as_ref(), &old);
        }
        if self.store.local_dir().is_some() {
            let _ = self.store.delete(LEGACY_CONTROL);
        }
        // (Objects this checkpoint still names stay, whatever their age.)
        if let Ok(keys) = self.store.list(BASE_PREFIX) {
            let old: Vec<String> = keys
                .into_iter()
                .filter(|k| base_key_generation(k).is_some_and(|g| g < generation) && !self.referenced.contains(k))
                .collect();
            delete_many(self.store.as_ref(), &old);
        }
    }
}

/// Objects of one table by tid range (a range larger than `SEGMENT_BYTES`
/// has several, in order; an empty range has none and no entry).
type RangeObjects = BTreeMap<u64, Vec<(u128, String)>>;

/// A 128-bit hash of segment bytes, keyed per process (two SipHash keys)
/// so rows cannot be crafted to collide with a segment they differ from.
struct SegmentHasher(std::collections::hash_map::RandomState, std::collections::hash_map::RandomState);

impl SegmentHasher {
    fn new() -> SegmentHasher {
        use std::collections::hash_map::RandomState;
        SegmentHasher(RandomState::new(), RandomState::new())
    }
    fn hash(&self, data: &[u8]) -> u128 {
        use std::hash::BuildHasher;
        ((self.0.hash_one(data) as u128) << 64) | self.1.hash_one(data) as u128
    }
}

impl Storage {
    pub fn in_memory() -> Storage {
        Storage {
            store: None,
            relations: HashMap::new(),
            names: HashMap::new(),
            sequences: std::sync::Mutex::new(BTreeMap::new()),
            next_oid: FIRST_NORMAL_OID,
            xact: RwLock::new(XactState { next_xid: FIRST_NORMAL_XID, ..Default::default() }),
            clog: Clog::default(),
            flusher: None,
            wal_size: AtomicU64::new(0),
            applied_lsn: AtomicU64::new(0),
            checkpoint_gen: AtomicU64::new(0),
            tid_epoch: 0,
            wal_marks: AtomicBool::new(false),
            dead_tuples: AtomicUsize::new(0),
            read_only: false,
            segment_objects: HashMap::new(),
            segment_hasher: SegmentHasher::new(),
            cleanups: std::sync::Mutex::new(Vec::new()),
            hinted: Arc::new(std::sync::Mutex::new(0)),
        }
    }

    /// Open (or initialise) a local data directory and run crash recovery.
    pub fn open(dir: &Path) -> Result<Storage> {
        Storage::open_store(Arc::new(FsStore::new(dir)?))
    }

    /// Open a store as the primary: recover, then take over the WAL.
    pub fn open_store(store: Arc<dyn BlobStore>) -> Result<Storage> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            let (mut s, wal, replayed, had_control) = Storage::load(store.clone(), false, false)?;
            let sink = match store.local_dir() {
                Some(dir) => WalSink::File(OpenOptions::new().create(true).read(true).write(true).open(dir.join(WAL_FILE))?),
                None => WalSink::Objects(store.clone()),
            };
            *s.wal_size.get_mut() = wal.file_len;
            let flusher = Arc::new(WalFlusher::new(sink, s.applied_lsn() + 1, wal.file_len, wal.segments, wal.redo_lsn));
            s.flusher = Some(flusher.clone());
            if store.local_dir().is_none() {
                // Claim the next LSN with an empty record. A previous primary
                // that is still running now fails its next write instead of
                // ours. If someone wrote there first, recover again.
                let seq = flusher.append(encode_payload(&[s.wal_mark()]));
                if let Err(e) = flusher.flush_upto(seq) {
                    if flusher.is_fenced() && attempt < 5 {
                        continue;
                    }
                    return Err(e);
                }
                *s.applied_lsn.get_mut() = flusher.last_lsn();
                if !had_control || flusher.segment_count() > CHECKPOINT_WAL_SEGMENTS / 2 {
                    s.checkpoint()?;
                }
            } else if !had_control || replayed > 0 {
                s.checkpoint()?;
            }
            return Ok(s);
        }
    }

    /// Open a store as a read-only replica (no WAL is written, nothing is
    /// repaired). Use `fetch_replica_update` to follow the primary.
    pub fn open_replica(store: Arc<dyn BlobStore>) -> Result<Storage> {
        Storage::open_replica_from(store, true)
    }

    /// Load a replica again from the newest checkpoint (found by listing,
    /// never from the hint, so a running replica cannot go back in time).
    pub fn reload_replica(store: Arc<dyn BlobStore>) -> Result<Storage> {
        Storage::open_replica_from(store, false)
    }

    fn open_replica_from(store: Arc<dyn BlobStore>, mut hint: bool) -> Result<Storage> {
        // A checkpoint on the primary can delete what we are reading; retry.
        let mut last = None;
        for attempt in 0..5 {
            match Storage::load(store.clone(), true, hint) {
                Ok((s, ..)) => return Ok(s),
                Err(e) => last = Some(e),
            }
            if hint {
                // a stale hint: list the control records instead, at once
                hint = false;
                continue;
            }
            if attempt < 4 {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        Err(last.unwrap())
    }

    /// Load the newest checkpoint and replay the WAL after it.
    /// Returns the storage, what was read of the WAL, how many records were
    /// replayed and whether a checkpoint existed.
    fn load(store: Arc<dyn BlobStore>, replica: bool, hint: bool) -> Result<(Storage, WalRead, usize, bool)> {
        let mut s = Storage::in_memory();
        s.store = Some(store.clone());
        s.read_only = replica;
        let control = find_control(store.as_ref(), hint)?;
        let had_control = control.is_some();
        let info = control.as_ref().map(CheckpointInfo::parse).transpose()?;
        // The control record names where the WAL to replay starts, so fetch
        // the WAL while the heap images load instead of after them: on an
        // object store a new replica otherwise waits for the LIST and the
        // GETs of up to hundreds of WAL objects once the heaps are in.
        // Objects after the newest checkpoint's redo LSN are kept until the
        // checkpoint after next, so they cannot vanish while we read.
        let after_lsn = info.as_ref().map_or(s.applied_lsn(), |c| c.redo_lsn);
        let (loaded, wal) = std::thread::scope(|scope| {
            let wal = scope.spawn(|| read_wal(store.as_ref(), after_lsn, !replica));
            let loaded = match info {
                Some(c) => s.load_checkpoint(c),
                None => Ok(()),
            };
            (loaded, wal.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
        });
        loaded?;
        let wal = wal?;
        let replayed = wal.records.len();
        s.apply_records(&wal.records)?;
        Ok((s, WalRead { records: Vec::new(), ..wal }, replayed, had_control))
    }

    /// Replay WAL records, which must continue exactly where we are.
    fn apply_records(&mut self, records: &[(u64, Vec<WalOp>)]) -> Result<()> {
        for (lsn, ops) in records {
            self.check_next_lsn(*lsn)?;
            for op in ops {
                if let WalOp::Mark { generation, tid_epoch, tables } = op {
                    self.check_mark(*lsn, *generation, *tid_epoch, tables)?;
                    continue;
                }
                self.redo(op.clone());
            }
            *self.applied_lsn.get_mut() = *lsn;
        }
        Ok(())
    }

    /// LSN of the last WAL record reflected in memory.
    fn applied_lsn(&self) -> u64 {
        self.applied_lsn.load(AtomicOrdering::Relaxed)
    }

    fn check_next_lsn(&self, lsn: u64) -> Result<()> {
        let applied = self.applied_lsn();
        if lsn != applied + 1 {
            return Err(PgError::new("XX001", format!("WAL is missing records {} to {}", applied + 1, lsn - 1)));
        }
        Ok(())
    }

    /// A mark record in the WAL: a replica checks that it holds what the
    /// primary held there (a primary replaying its own WAL has nothing to
    /// check).
    fn check_mark(&self, lsn: u64, generation: u64, tid_epoch: u64, tables: &[(Oid, u32, u32, u64)]) -> Result<()> {
        if self.read_only {
            if tid_epoch != self.tid_epoch || !self.matches_mark(tables) {
                return Err(PgError::new("XX001", format!("replica does not match the primary at WAL record {lsn}")));
            }
            self.checkpoint_gen.store(generation, AtomicOrdering::Relaxed);
            self.wal_marks.store(true, AtomicOrdering::Relaxed);
        }
        Ok(())
    }

    /// Whether WAL records only change rows and sequences (no DDL), so a
    /// replica can apply them with `apply_replica_rows` instead of taking
    /// the whole storage exclusively.
    pub fn changes_rows_only(records: &[(u64, Vec<WalOp>)]) -> bool {
        records.iter().flat_map(|(_, ops)| ops).all(|op| {
            matches!(op, WalOp::Insert { .. } | WalOp::Delete { .. } | WalOp::SetSequence { .. } | WalOp::DropSequence(_) | WalOp::Mark { .. })
        })
    }

    /// Replay row-only WAL records (`changes_rows_only`) under shared
    /// access, holding `locks` (the changed tables, exclusively).
    fn apply_row_records(&self, locks: &TableLocks<'_>, records: &[(u64, Vec<WalOp>)]) -> Result<()> {
        for (lsn, ops) in records {
            self.check_next_lsn(*lsn)?;
            for op in ops {
                match op {
                    WalOp::Insert { oid, tid, values } => {
                        if let Some(r) = self.relations.get(oid) {
                            let heap = r.heap_locked(locks)?;
                            heap.remove_tuple(*tid);
                            heap.insert_tuple(*tid, frozen(values.clone()));
                        }
                    }
                    WalOp::Delete { oid, tid } => {
                        if let Some(r) = self.relations.get(oid) {
                            r.heap_locked(locks)?.remove_tuple(*tid);
                        }
                    }
                    WalOp::SetSequence { name, last_value, is_called } => {
                        let seq = Sequence { last_value: *last_value, is_called: *is_called };
                        self.sequences.lock().unwrap_or_else(|p| p.into_inner()).insert(name.clone(), seq);
                    }
                    WalOp::DropSequence(name) => {
                        self.sequences.lock().unwrap_or_else(|p| p.into_inner()).remove(name);
                    }
                    // Row counts of tables we do not hold are read without
                    // their locks: on a replica this thread is the only one
                    // that changes tuples, and readers only read.
                    WalOp::Mark { generation, tid_epoch, tables } => self.check_mark(*lsn, *generation, *tid_epoch, tables)?,
                    _ => return Err(PgError::internal("DDL in a row-only WAL batch")),
                }
            }
            self.applied_lsn.store(*lsn, AtomicOrdering::Relaxed);
        }
        Ok(())
    }

    // ------------------------------------------------------------ replicas

    /// True for replicas and for a primary that another server superseded.
    pub fn is_read_only(&self) -> bool {
        self.read_only || self.flusher.as_ref().is_some_and(|f| f.is_fenced())
    }

    /// True for a primary that another server superseded.
    pub fn is_fenced(&self) -> bool {
        self.flusher.as_ref().is_some_and(|f| f.is_fenced())
    }

    /// True for a replica that follows a store.
    pub fn is_replica(&self) -> bool {
        self.read_only && self.store.is_some()
    }

    /// Stop being the primary (after being fenced) and follow the store as
    /// a replica from the last record this server wrote.
    pub fn demote(&mut self) {
        if let Some(f) = self.flusher.take() {
            *self.applied_lsn.get_mut() = f.last_lsn();
        }
        self.read_only = true;
        self.tid_epoch = UNKNOWN_EPOCH;
    }

    pub fn replica_position(&self) -> Option<ReplicaPosition> {
        if !self.is_replica() {
            return None;
        }
        Some(ReplicaPosition {
            store: self.store.clone()?,
            generation: self.checkpoint_gen.load(AtomicOrdering::Relaxed),
            tid_epoch: self.tid_epoch,
            applied_lsn: self.applied_lsn(),
            marks: self.wal_marks.load(AtomicOrdering::Relaxed),
        })
    }

    /// The mark record for this point of the WAL (see `WalOp::Mark`).
    fn wal_mark(&self) -> WalOp {
        let mut tables: Vec<(Oid, u32, u32, u64)> = self
            .relations
            .values()
            .map(|r| (r.def.oid, r.def.columns.len() as u32, r.def.indexes.len() as u32, r.heap().tuples.len() as u64))
            .collect();
        tables.sort_unstable();
        WalOp::Mark { generation: self.checkpoint_gen.load(AtomicOrdering::Relaxed), tid_epoch: self.tid_epoch, tables }
    }

    /// Whether memory holds what a mark record says the primary held.
    fn matches_mark(&self, tables: &[(Oid, u32, u32, u64)]) -> bool {
        tables.len() == self.relations.len()
            && tables.iter().all(|&(oid, columns, indexes, tuples)| {
                self.relations.get(&oid).is_some_and(|r| {
                    r.def.columns.len() as u32 == columns
                        && r.def.indexes.len() as u32 == indexes
                        && r.heap().tuples.len() as u64 == tuples
                })
            })
    }

    /// Find out (without holding the storage lock) what a replica at `pos`
    /// is missing.
    ///
    /// A new checkpoint does not make a replica start over unless it
    /// renumbered tuple ids (a new tid epoch, which only happens once
    /// removed versions leave many empty slots): the replica keeps its
    /// memory and continues with the WAL, so adding replicas does not
    /// multiply full reloads of the database at every checkpoint. The WAL a
    /// checkpoint covers is kept until the next one for replicas that were
    /// a little behind.
    pub fn fetch_replica_update(pos: &ReplicaPosition) -> Result<ReplicaUpdate> {
        if let Some(update) = Storage::follow_wal(pos)? {
            return Ok(update);
        }
        let store = pos.store.as_ref();
        let reload = || -> Result<ReplicaUpdate> { Ok(ReplicaUpdate::Reload(Box::new(Storage::reload_replica(pos.store.clone())?))) };
        for _ in 0..3 {
            let newest = newest_control(store)?;
            let generation = newest.as_ref().map(|(g, _)| *g).unwrap_or(0);
            let checkpoint = match &newest {
                Some((g, key)) if *g != pos.generation => {
                    let Some(data) = store.get(key)? else { continue };
                    let info = CheckpointInfo::parse(&Control { generation: *g, data })?;
                    if pos.tid_epoch == UNKNOWN_EPOCH || info.tid_epoch != Some(pos.tid_epoch) {
                        // tuple ids were renumbered (or we cannot tell)
                        return reload();
                    }
                    Some(Box::new(info))
                }
                Some(_) => None,
                None if pos.generation != 0 => return reload(),
                None => None,
            };
            let wal = read_wal(store, pos.applied_lsn, false)?;
            // WAL written after a new checkpoint is only listed once its
            // control record exists, so if the newest checkpoint is still the
            // one we looked at, what we just read cannot belong to a later
            // one that might have renumbered tuple ids.
            if newest_control(store)?.map(|(g, _)| g).unwrap_or(0) != generation {
                continue;
            }
            let continues = match wal.records.first() {
                Some((lsn, _)) => *lsn == pos.applied_lsn + 1,
                // nothing new: fine unless the checkpoint covers WAL we
                // never saw (it has been deleted)
                None => checkpoint.as_ref().is_none_or(|c| c.redo_lsn <= pos.applied_lsn),
            };
            if !continues {
                return reload();
            }
            if wal.records.is_empty() && checkpoint.is_none() {
                return Ok(ReplicaUpdate::None);
            }
            return Ok(ReplicaUpdate::Apply { records: wal.records, generation: Some(generation), checkpoint });
        }
        reload()
    }

    /// The cheap way to poll (object stores whose primary writes marks):
    /// the next WAL object has a known name, so one GET answers "anything
    /// new?" — no LIST, whose price and size grow with the number of WAL
    /// objects kept. If it exists, one LIST of the keys after it finds the
    /// rest, fetched in parallel. Tuple ids need no separate check: a
    /// checkpoint that renumbers them writes a mark first, which makes the
    /// replica reload when it gets there. When nothing is new, a GET of the
    /// replica's control record tells whether the WAL it needs is still
    /// there (that record is removed when a later checkpoint is done, at
    /// the same time as the WAL the replica is waiting for). None: use
    /// the listing path.
    fn follow_wal(pos: &ReplicaPosition) -> Result<Option<ReplicaUpdate>> {
        let store = pos.store.as_ref();
        if !pos.marks || pos.tid_epoch == UNKNOWN_EPOCH || pos.generation == 0 || store.local_dir().is_some() {
            return Ok(None);
        }
        let first = wal_key(pos.applied_lsn + 1);
        let Some(data) = store.get(&first)? else {
            return Ok(match store.get(&control_key(pos.generation))? {
                Some(_) => Some(ReplicaUpdate::None),
                None => None,
            });
        };
        let mut objects = vec![(first.clone(), Some(data))];
        let later: Vec<String> = store.list_after(WAL_PREFIX, &first)?.into_iter().filter(|k| wal_key_lsn(k).is_some()).collect();
        objects.extend(later.iter().cloned().zip(get_many(store, &later)?));
        let mut records = Vec::new();
        let mut next = pos.applied_lsn + 1;
        for (key, data) in objects {
            // stop at a gap: whatever follows is read on the next poll
            let Some(data) = data else { break };
            if wal_key_lsn(&key) != Some(next) {
                break;
            }
            let (frames, valid_end) = parse_frames(&data);
            if valid_end != data.len() || frames.first().is_none_or(|f| f.0 != next) {
                return Err(PgError::new("XX001", format!("invalid WAL object \"{key}\"")));
            }
            for (lsn, payload) in frames {
                if lsn != next {
                    return Err(PgError::new("XX001", format!("invalid WAL object \"{key}\"")));
                }
                records.push((lsn, decode_payload(payload)?));
                next += 1;
            }
        }
        Ok(Some(ReplicaUpdate::Apply { records, generation: None, checkpoint: None }))
    }

    /// Apply what `fetch_replica_update` found. Returns false if the
    /// records do not continue where this replica is (nothing is changed)
    /// or if, on reaching the new checkpoint, this replica does not hold
    /// what the checkpoint holds; the caller must then reload.
    pub fn apply_replica_update(&mut self, records: &[(u64, Vec<WalOp>)], generation: Option<u64>, checkpoint: Option<&CheckpointInfo>) -> bool {
        Storage::follow_update(self, |s| s, |s, r| s.apply_records(r), records, generation, checkpoint)
    }

    /// `apply_replica_update` for records that only change rows
    /// (`changes_rows_only`), under shared access to the storage.
    ///
    /// Taking the storage exclusively would make every query on the replica
    /// wait: the lock prefers writers, so new queries queue behind the
    /// update, which itself waits for the longest query in progress. Under
    /// a heavy read load (the reason to add replicas) one slow report then
    /// stalls every short query once per poll. Here only the tables the
    /// records change are locked (exclusively, all at once in OID order,
    /// so a transaction that changed several tables still appears whole),
    /// and queries on the other tables go on as if nothing happened.
    pub fn apply_replica_rows(&self, records: &[(u64, Vec<WalOp>)], generation: Option<u64>, checkpoint: Option<&CheckpointInfo>) -> bool {
        debug_assert!(Storage::changes_rows_only(records));
        let mut changed: Vec<Oid> = records
            .iter()
            .flat_map(|(_, ops)| ops)
            .filter_map(|op| match op {
                WalOp::Insert { oid, .. } | WalOp::Delete { oid, .. } => Some(*oid),
                _ => None,
            })
            .collect();
        changed.sort_unstable();
        changed.dedup();
        let locks = self.lock_tables(&[], &changed);
        let mut me = (self, &locks);
        Storage::follow_update(&mut me, |m| m.0, |m, r| m.0.apply_row_records(m.1, r), records, generation, checkpoint)
    }

    /// The steps of following the primary, shared by the exclusive and the
    /// shared way of applying records.
    fn follow_update<T>(
        this: &mut T,
        st: impl Fn(&T) -> &Storage,
        mut apply: impl FnMut(&mut T, &[(u64, Vec<WalOp>)]) -> Result<()>,
        records: &[(u64, Vec<WalOp>)],
        generation: Option<u64>,
        checkpoint: Option<&CheckpointInfo>,
    ) -> bool {
        if records.first().is_some_and(|(lsn, _)| *lsn != st(this).applied_lsn() + 1) {
            return false;
        }
        if let Some(c) = checkpoint {
            let upto = records.partition_point(|(lsn, _)| *lsn <= c.redo_lsn);
            if apply(this, &records[..upto]).is_err() {
                return false;
            }
            if st(this).applied_lsn() == c.redo_lsn && !st(this).matches_checkpoint(c) {
                return false;
            }
            if apply(this, &records[upto..]).is_err() {
                return false;
            }
        } else if apply(this, records).is_err() {
            return false;
        }
        let s = st(this);
        if let Some(g) = generation {
            s.checkpoint_gen.store(g, AtomicOrdering::Relaxed);
        }
        if checkpoint.is_some_and(|c| c.marks) {
            s.wal_marks.store(true, AtomicOrdering::Relaxed);
        }
        true
    }

    /// Whether memory holds the tables (and row counts) of a checkpoint.
    fn matches_checkpoint(&self, c: &CheckpointInfo) -> bool {
        c.tables.len() == self.relations.len()
            && c.tables.iter().all(|(def, _, _, live)| {
                self.relations.get(&def.oid).is_some_and(|r| {
                    r.def.name == def.name
                        && r.def.columns.len() == def.columns.len()
                        && r.def.indexes.len() == def.indexes.len()
                        && live.is_none_or(|n| r.heap().tuples.len() as u64 == n)
                })
            })
    }

    /// LSN of the last WAL record this server has applied or written.
    pub fn last_lsn(&self) -> u64 {
        match &self.flusher {
            Some(f) => f.last_lsn(),
            None => self.applied_lsn(),
        }
    }

    /// Where the data lives, for messages.
    pub fn location(&self) -> String {
        self.store.as_ref().map(|s| s.describe()).unwrap_or_else(|| "memory".into())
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

    /// Lock tables for one statement: `reads` in shared mode and `writes`
    /// in exclusive mode (a table in both is locked exclusively). Locks are
    /// taken in OID order, so statements cannot deadlock on them. Unknown
    /// OIDs are skipped.
    pub fn lock_tables(&self, reads: &[Oid], writes: &[Oid]) -> TableLocks<'_> {
        let mut want: Vec<(Oid, bool)> = reads.iter().map(|&o| (o, false)).chain(writes.iter().map(|&o| (o, true))).collect();
        // exclusive sorts after shared for the same oid; keep the last
        want.sort_unstable();
        let mut held: Vec<(Oid, TableGuard<'_>)> = Vec::with_capacity(want.len());
        for (k, &(oid, write)) in want.iter().enumerate() {
            if want.get(k + 1).is_some_and(|&(o, _)| o == oid) {
                continue;
            }
            let Some(rel) = self.relations.get(&oid) else { continue };
            let g = if write {
                TableGuard::Write(rel.lock.write().unwrap_or_else(|p| p.into_inner()))
            } else {
                TableGuard::Read(rel.lock.read().unwrap_or_else(|p| p.into_inner()))
            };
            held.push((oid, g));
        }
        LOCKS_HELD.with(|h| h.set(h.get() + held.len()));
        TableLocks { held }
    }

    /// Debug check that a statement holds a table's lock before reading it.
    #[inline]
    fn debug_check_locked(&self, rel: &Relation) {
        debug_assert!(rel.is_locked(), "table \"{}\" read without its lock", rel.def.name);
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

    fn xact(&self) -> RwLockWriteGuard<'_, XactState> {
        self.xact.write().unwrap_or_else(|p| p.into_inner())
    }

    fn xact_read(&self) -> RwLockReadGuard<'_, XactState> {
        self.xact.read().unwrap_or_else(|p| p.into_inner())
    }

    pub fn begin(&self) -> Transaction {
        let xid = {
            let mut x = self.xact();
            let xid = x.next_xid;
            x.next_xid += 1;
            self.clog.set(xid, TxStatus::InProgress);
            x.active.insert(xid);
            xid
        };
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
            repeatable: false,
            iso_snap: None,
            locked: Vec::new(),
        }
    }

    /// Fix the transaction-wide snapshot of a REPEATABLE READ transaction.
    pub fn fix_isolation_snapshot(&self, tx: &mut Transaction) {
        let s = self.snapshot_now(tx);
        tx.iso_snap = Some((s.xmax, s.active));
    }

    pub fn snapshot(&self, tx: &Transaction) -> Snapshot {
        if let Some((xmax, active)) = &tx.iso_snap {
            return Snapshot { xid: tx.xid, cid: tx.cid, xmax: *xmax, active: active.clone() };
        }
        self.snapshot_now(tx)
    }

    fn snapshot_now(&self, tx: &Transaction) -> Snapshot {
        let (xmax, mut active) = {
            let x = self.xact_read();
            (x.next_xid, x.active.iter().copied().filter(|x| *x != tx.xid).collect::<Vec<Xid>>())
        };
        active.sort_unstable();
        Snapshot { xid: tx.xid, cid: tx.cid, xmax, active }
    }

    /// Whether no transaction is running.
    pub fn no_active_xacts(&self) -> bool {
        self.xact_read().active.is_empty()
    }

    /// Mark the beginning of a statement (for statement-level undo on retry).
    pub fn start_statement(&self, tx: &mut Transaction) {
        tx.stmt_undo_mark = tx.undo.len();
        tx.stmt_redo_mark = tx.redo.len();
    }

    /// Mark the end of a command: later commands see this one's effects.
    pub fn command_counter_increment(&self, tx: &mut Transaction) {
        tx.cid += 1;
    }

    /// Undo the effects of the current statement (used before a retry).
    /// Statements that only hold the storage lock in shared mode change
    /// tuples only, so this takes the locks of the tables it touches.
    pub fn undo_statement(&self, tx: &mut Transaction) {
        let ops: Vec<UndoOp> = tx.undo.drain(tx.stmt_undo_mark..).collect();
        self.undo_tuples(ops);
        tx.redo.truncate(tx.stmt_redo_mark);
    }

    /// Undo the current statement with exclusive access (DDL statements
    /// may have changed the catalog as well).
    pub fn undo_statement_exclusive(&mut self, tx: &mut Transaction) {
        while tx.undo.len() > tx.stmt_undo_mark {
            let op = tx.undo.pop().unwrap();
            self.apply_undo(op);
        }
        tx.redo.truncate(tx.stmt_redo_mark);
    }

    /// Undo tuple-level operations (newest last) under the tables' locks.
    fn undo_tuples(&self, ops: Vec<UndoOp>) {
        if ops.is_empty() {
            return;
        }
        let mut oids: Vec<Oid> = ops
            .iter()
            .filter_map(|op| match op {
                UndoOp::Insert { oid, .. } | UndoOp::SetXmax { oid, .. } => Some(*oid),
                _ => None,
            })
            .collect();
        oids.sort_unstable();
        oids.dedup();
        let locks = self.lock_tables(&[], &oids);
        for op in ops.into_iter().rev() {
            let oid = match &op {
                UndoOp::Insert { oid, .. } | UndoOp::SetXmax { oid, .. } => *oid,
                _ => {
                    debug_assert!(false, "catalog undo needs exclusive access");
                    continue;
                }
            };
            let Some(heap) = self.relations.get(&oid).and_then(|r| r.heap_locked(&locks).ok()) else { continue };
            undo_tuple(heap, op);
        }
    }

    fn apply_undo(&mut self, op: UndoOp) {
        match op {
            UndoOp::Insert { oid, .. } | UndoOp::SetXmax { oid, .. } => {
                if let Some(r) = self.relations.get_mut(&oid) {
                    undo_tuple(r.heap_mut(), op);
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
                self.relations.insert(def.oid, Relation::new(def, heap));
            }
            UndoOp::DropSequence(name) => {
                self.sequences.lock().unwrap().remove(&name);
            }
            UndoOp::RestoreSequence(name, seq) => {
                self.sequences.lock().unwrap().insert(name, seq);
            }
        }
    }

    /// Commit with the storage held exclusively (tests, sequences).
    pub fn commit(&mut self, tx: Transaction) -> Result<()> {
        let r = self.commit_shared(tx);
        self.maintenance();
        r
    }

    /// Commit, waiting for the WAL flush in place.
    pub fn commit_shared(&self, mut tx: Transaction) -> Result<()> {
        match self.commit_start(&mut tx) {
            Err(e) => {
                self.abort_tuples(tx);
                return Err(e);
            }
            Ok(Some((f, seq))) => {
                if let Err(e) = f.flush_upto(seq) {
                    self.abort_tuples(tx);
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
    pub fn commit_start(&self, tx: &mut Transaction) -> Result<Option<(Arc<WalFlusher>, u64)>> {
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
        if self.read_only {
            return Err(read_only_error("a write"));
        }
        self.write_wal(&tx.redo)
    }

    /// Second half of a commit: make the transaction visible.
    pub fn commit_finish(&self, tx: Transaction) {
        // row locks end with the transaction
        if !tx.locked.is_empty() {
            let mut oids: Vec<Oid> = tx.locked.iter().map(|(o, _)| *o).collect();
            oids.sort_unstable();
            oids.dedup();
            let locks = self.lock_tables(&[], &oids);
            for (oid, tid) in &tx.locked {
                let Some(heap) = self.relations.get(oid).and_then(|r| r.heap_locked(&locks).ok()) else { continue };
                if let Some(t) = heap.tuples.get_mut(tid) {
                    if t.xmax == tx.xid && t.cmax == LOCK_CMAX {
                        t.xmax = INVALID_XID;
                        t.cmax = 0;
                    }
                }
            }
        }
        self.clog.set(tx.xid, TxStatus::Committed);
        let mut x = self.xact();
        x.active.remove(&tx.xid);
        x.waiting.remove(&tx.xid);
    }

    /// Whether the transaction changed the catalog or sequences (its undo
    /// then needs exclusive access to the storage).
    pub fn has_catalog_undo(tx: &Transaction) -> bool {
        tx.undo.iter().any(|op| !matches!(op, UndoOp::Insert { .. } | UndoOp::SetXmax { .. }))
    }

    /// Abort with exclusive access (any kind of transaction).
    pub fn abort(&mut self, mut tx: Transaction) {
        while let Some(op) = tx.undo.pop() {
            self.apply_undo(op);
        }
        self.end_xact(tx.xid, TxStatus::Aborted);
        self.maintenance();
    }

    /// Abort a transaction that only changed tuples, holding the storage
    /// in shared mode (see `has_catalog_undo`).
    pub fn abort_tuples(&self, mut tx: Transaction) {
        let ops = std::mem::take(&mut tx.undo);
        self.undo_tuples(ops);
        self.end_xact(tx.xid, TxStatus::Aborted);
    }

    fn end_xact(&self, xid: Xid, status: TxStatus) {
        self.clog.set(xid, status);
        let mut x = self.xact();
        x.active.remove(&xid);
        x.waiting.remove(&xid);
    }

    /// Whether a checkpoint or vacuum is due and possible now (no
    /// transaction running); run it with `maintenance`.
    pub fn needs_maintenance(&self) -> bool {
        self.no_active_xacts() && self.maintenance_due()
    }

    /// Whether a checkpoint or vacuum is due, transactions running or not.
    pub fn maintenance_due(&self) -> bool {
        let segments = self.flusher.as_ref().map(|f| f.segment_count()).unwrap_or(0);
        self.wal_size.load(AtomicOrdering::Relaxed) > CHECKPOINT_WAL_SIZE
            || segments > CHECKPOINT_WAL_SEGMENTS
            || self.dead_tuples.load(AtomicOrdering::Relaxed) > 10_000
    }

    /// Checkpoint or vacuum if due (PostgreSQL's checkpointer and autovacuum).
    pub fn maintenance(&mut self) {
        if !self.xact.get_mut().unwrap_or_else(|p| p.into_inner()).active.is_empty() {
            return;
        }
        let segments = self.flusher.as_ref().map(|f| f.segment_count()).unwrap_or(0);
        if *self.wal_size.get_mut() > CHECKPOINT_WAL_SIZE || segments > CHECKPOINT_WAL_SEGMENTS {
            // A failed checkpoint is not fatal: the WAL still has everything.
            if let Ok(Some(cleanup)) = self.checkpoint_deferred() {
                let mut running = self.cleanups.lock().unwrap_or_else(|p| p.into_inner());
                running.retain(|h| !h.is_finished());
                running.push(std::thread::spawn(move || cleanup.run()));
            }
        } else if *self.dead_tuples.get_mut() > 10_000 {
            self.vacuum();
        }
    }

    pub fn xact_status(&self, xid: Xid) -> TxStatus {
        self.clog.get(xid)
    }

    /// Register that `me` waits for `other`; detects simple deadlock cycles.
    pub fn set_waiting(&self, me: Xid, other: Xid) -> Result<()> {
        let mut x = self.xact();
        let mut cur = other;
        let mut seen = HashSet::new();
        while let Some(&next) = x.waiting.get(&cur) {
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
        x.waiting.insert(me, other);
        Ok(())
    }

    pub fn clear_waiting(&self, me: Xid) {
        self.xact().waiting.remove(&me);
    }

    // ------------------------------------------------------------ tuple access

    /// Visible tuples of a relation, in physical order.
    pub fn scan<'a>(
        &'a self,
        oid: Oid,
        snap: &'a Snapshot,
    ) -> Result<impl Iterator<Item = (Tid, &'a [Value])> + 'a> {
        let rel = self.rel(oid)?;
        self.debug_check_locked(rel);
        let clog = &self.clog;
        Ok(rel
            .heap()
            .tuples
            .iter()
            .filter(move |(_, t)| snap.visible(t, clog))
            .map(|(tid, t)| (tid, t.values.as_slice())))
    }

    /// Slot range of a table's heap (see `scan_slots`).
    pub fn scan_bounds(&self, oid: Oid) -> Result<(usize, usize)> {
        let rel = self.rel(oid)?;
        self.debug_check_locked(rel);
        Ok(rel.heap().tuples.slot_bounds())
    }

    /// Visible tuples in heap slots `lo..hi`, in physical order. Scanning
    /// consecutive ranges yields the same rows as `scan`.
    pub fn scan_slots<'a>(&'a self, oid: Oid, snap: &'a Snapshot, lo: usize, hi: usize) -> Result<impl Iterator<Item = &'a [Value]> + 'a> {
        let rel = self.rel(oid)?;
        self.debug_check_locked(rel);
        let clog = &self.clog;
        Ok(rel.heap().tuples.slot_range(lo, hi).filter(move |t| snap.visible(t, clog)).map(|t| t.values.as_slice()))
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
        self.debug_check_locked(rel);
        let clog = &self.clog;
        Ok(rel.heap().tuples.slot_range_tid(lo, hi).filter(move |(_, t)| snap.visible(t, clog)).map(|(tid, t)| (tid, t.values.as_slice())))
    }

    /// All visible tuples, borrowed from the heap.
    pub fn scan_rows<'a>(&'a self, oid: Oid, snap: &Snapshot) -> Result<Vec<&'a [Value]>> {
        let rel = self.rel(oid)?;
        self.debug_check_locked(rel);
        Ok(rel.heap().tuples.values().filter(|t| snap.visible(t, &self.clog)).map(|t| t.values.as_slice()).collect())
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
        self.debug_check_locked(rel);
        let mut out = Vec::new();
        for tid in rel.heap().indexes[index_no].lookup(key) {
            if let Some(t) = rel.heap().tuples.get(tid) {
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
        // planning runs before the statement locks its tables
        debug_assert_eq!(LOCKS_HELD.with(|h| h.get()), 0, "planner ran while holding table locks");
        let _g = rel.lock.read().unwrap_or_else(|p| p.into_inner());
        let Some(idx) = rel.heap().indexes.get(index_no) else { return false };
        if idx.len() <= 1000 {
            return true;
        }
        let Some((min, max)) = idx.int_bounds() else { return false };
        let (min, max) = (min as i128, max as i128);
        let l = lo.map_or(min, |v| (v as i128).max(min));
        let h = hi.map_or(max, |v| (v as i128).min(max));
        (h - l) * 10 <= max - min
    }

    /// Tids (in tid order, without duplicates) of the tuples whose single
    /// integer index key is in `list`, or within `lo..=hi`.
    pub fn index_range_tids(&self, oid: Oid, index_no: usize, list: Option<&[i64]>, lo: Option<i64>, hi: Option<i64>) -> Result<Option<Vec<Tid>>> {
        let rel = self.rel(oid)?;
        self.debug_check_locked(rel);
        let idx = &rel.heap().indexes[index_no];
        let mut tids: Vec<Tid> = Vec::new();
        match list {
            Some(list) => {
                for &v in list {
                    tids.extend_from_slice(idx.lookup_int(v));
                }
            }
            None => {
                if let (Some(l), Some(h)) = (lo, hi) {
                    if l > h {
                        return Ok(Some(Vec::new()));
                    }
                }
                for (_, t) in idx.int_range(lo, hi) {
                    tids.extend_from_slice(t.as_slice());
                }
                if hi.is_none() {
                    // an unbounded top used to take in the NULL keys as well
                    // (the conditions are rechecked, so they never matched)
                    for t in idx.other_keys() {
                        tids.extend_from_slice(t.as_slice());
                    }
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
        self.debug_check_locked(rel);
        if !matches!(rel.def.columns.get(col)?.ty, crate::types::DataType::Int2 | crate::types::DataType::Int4 | crate::types::DataType::Int8) {
            return None;
        }
        let ii = rel.heap().indexes.iter().position(|i| i.columns.len() == 1 && i.columns[0] == col)?;
        let has_null = rel.heap().indexes[ii].has_null();
        Some((ii, has_null, rel.heap().tuples.len()))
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
        let rel = self.rel(oid)?;
        self.debug_check_locked(rel);
        let idx = &rel.heap().indexes[index_no];
        if let (Some(l), Some(h)) = (lo, hi) {
            if l > h {
                return Ok(Box::new(std::iter::empty()));
            }
        }
        let ints = idx.int_range(lo, hi).map(|(_, t)| t);
        // the NULL keys (after the integers) only without bounds
        let with_nulls = lo.is_none() && hi.is_none();
        let nulls = idx.other_keys().filter(move |_| with_nulls);
        let keys: Box<dyn Iterator<Item = &heap::TidList>> =
            if desc { Box::new(nulls.rev().chain(ints.rev())) } else { Box::new(ints.chain(nulls)) };
        let clog = &self.clog;
        let tuples = &rel.heap().tuples;
        Ok(Box::new(keys.flat_map(move |t| {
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
        self.debug_check_locked(rel);
        let clog = &self.clog;
        Ok(tids.iter().filter_map(move |tid| {
            let t = rel.heap().tuples.get(tid)?;
            snap.visible(t, clog).then_some((*tid, t.values.as_slice()))
        }))
    }

    fn check_unique(&self, tx: &Transaction, oid: Oid, values: &[Value], skip: Option<Tid>) -> Result<()> {
        let rel = self.rel(oid)?;
        self.debug_check_locked(rel);
        for (i, idx) in rel.def.indexes.iter().enumerate() {
            if !idx.unique {
                continue;
            }
            let key = rel.heap().indexes[i].key_of(values);
            if key.0.iter().any(|v| v.is_null()) {
                continue; // NULLs are distinct
            }
            for tid in rel.heap().indexes[i].lookup(&key) {
                if Some(*tid) == skip {
                    continue;
                }
                let t = &rel.heap().tuples[tid];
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

    /// Insert a tuple; `locks` must hold the table exclusively.
    pub fn insert(&self, locks: &TableLocks<'_>, tx: &mut Transaction, oid: Oid, values: Vec<Value>) -> Result<Tid> {
        Self::check_not_null(&self.rel(oid)?.def, &values)?;
        self.check_unique(tx, oid, &values, None)?;
        let logged = self.flusher.is_some();
        let heap = self.rel(oid)?.heap_locked(locks)?;
        let tid = heap.alloc_tid();
        let redo = if logged { Some(values.clone()) } else { None };
        heap.insert_tuple(tid, Tuple { xmin: tx.xid, xmax: INVALID_XID, cmin: tx.cid, cmax: 0, values });
        tx.undo.push(UndoOp::Insert { oid, tid });
        if let Some(values) = redo {
            tx.redo.push(WalOp::Insert { oid, tid, values });
        }
        tx.wrote = true;
        Ok(tid)
    }

    /// Mark a tuple deleted by `tx` (heap_delete). Handles write conflicts.
    pub fn delete(&self, locks: &TableLocks<'_>, tx: &mut Transaction, oid: Oid, tid: Tid) -> Result<()> {
        let heap = self.rel(oid)?.heap_locked(locks)?;
        let status = {
            let t = heap.tuples.get(&tid).ok_or_else(|| PgError::internal("tuple vanished"))?;
            if t.xmax == INVALID_XID || t.xmax == tx.xid {
                None
            } else {
                Some((t.xmax, self.clog.get(t.xmax)))
            }
        };
        match status {
            Some((x, TxStatus::InProgress)) => return Err(PgError::wait_for(x)),
            Some((_, TxStatus::Committed)) => return Err(conflict_error(tx)),
            _ => {}
        }
        let cid = tx.cid;
        let xid = tx.xid;
        let t = heap.tuples.get_mut(&tid).unwrap();
        if t.xmax == xid && t.cmax != LOCK_CMAX {
            // already deleted by this transaction in an earlier command
            return Ok(());
        }
        tx.undo.push(UndoOp::SetXmax { oid, tid, old_xmax: t.xmax, old_cmax: t.cmax });
        t.xmax = xid;
        t.cmax = cid;
        if self.flusher.is_some() {
            tx.redo.push(WalOp::Delete { oid, tid });
        }
        tx.wrote = true;
        self.dead_tuples.fetch_add(1, AtomicOrdering::Relaxed);
        Ok(())
    }

    /// SELECT ... FOR UPDATE: lock a row until the end of the transaction.
    /// Other writers (and lockers) of the row wait for this transaction.
    pub fn lock_row(&self, locks: &TableLocks<'_>, tx: &mut Transaction, oid: Oid, tid: Tid) -> Result<()> {
        let heap = self.rel(oid)?.heap_locked(locks)?;
        let status = {
            let t = heap.tuples.get(&tid).ok_or_else(|| PgError::internal("tuple vanished"))?;
            if t.xmax == INVALID_XID || t.xmax == tx.xid {
                None
            } else {
                Some((t.xmax, self.clog.get(t.xmax)))
            }
        };
        match status {
            Some((x, TxStatus::InProgress)) => return Err(PgError::wait_for(x)),
            Some((_, TxStatus::Committed)) => return Err(conflict_error(tx)),
            _ => {}
        }
        let xid = tx.xid;
        let t = heap.tuples.get_mut(&tid).unwrap();
        if t.xmax == xid {
            return Ok(());
        }
        tx.undo.push(UndoOp::SetXmax { oid, tid, old_xmax: t.xmax, old_cmax: t.cmax });
        t.xmax = xid;
        t.cmax = LOCK_CMAX;
        tx.locked.push((oid, tid));
        Ok(())
    }

    /// Roll the transaction back to a savepoint mark.
    pub fn savepoint_mark(&self, tx: &Transaction) -> (usize, usize) {
        (tx.undo.len(), tx.redo.len())
    }

    pub fn rollback_to_mark(&mut self, tx: &mut Transaction, mark: (usize, usize)) {
        while tx.undo.len() > mark.0 {
            let op = tx.undo.pop().unwrap();
            self.apply_undo(op);
        }
        tx.redo.truncate(mark.1);
    }

    /// heap_update: delete the old version and insert the new one.
    pub fn update(&self, locks: &TableLocks<'_>, tx: &mut Transaction, oid: Oid, tid: Tid, values: Vec<Value>) -> Result<Tid> {
        Self::check_not_null(&self.rel(oid)?.def, &values)?;
        if !locks.writes(oid) {
            return Err(PgError::internal("table is not locked for writing"));
        }
        // Like a HOT update, a new version whose unique keys equal the old
        // version's cannot introduce a duplicate: the old version already
        // held those keys.
        let keys_unchanged = {
            let rel = self.rel(oid)?;
            let old = rel.heap().tuples.get(&tid).ok_or_else(|| PgError::internal("tuple vanished"))?;
            rel.def.indexes.iter().zip(&rel.heap().indexes).filter(|(d, _)| d.unique).all(|(_, idx)| {
                idx.columns.iter().all(|&c| old.values[c].sort_cmp(&values[c]) == std::cmp::Ordering::Equal)
            })
        };
        self.delete(locks, tx, oid, tid)?;
        if !keys_unchanged {
            self.check_unique(tx, oid, &values, Some(tid))?;
        }
        let logged = self.flusher.is_some();
        let heap = self.rel(oid)?.heap_locked(locks)?;
        let ntid = heap.alloc_tid();
        let redo = if logged { Some(values.clone()) } else { None };
        heap.insert_tuple(ntid, Tuple { xmin: tx.xid, xmax: INVALID_XID, cmin: tx.cid, cmax: 0, values });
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
        self.relations.insert(def.oid, Relation::new(def, heap));
        tx.wrote = true;
        Ok(())
    }

    pub fn drop_table(&mut self, tx: &mut Transaction, oid: Oid) -> Result<()> {
        let (def, heap) = self.relations.remove(&oid).ok_or_else(|| PgError::internal("no such table"))?.into_parts();
        self.names.remove(&def.name);
        // drop owned sequences (serial columns)
        let prefix = format!("{}_", def.name);
        let owned: Vec<String> = self
            .sequences
            .lock()
            .unwrap()
            .keys()
            .filter(|n| n.starts_with(&prefix) && n.ends_with("_seq"))
            .filter(|n| {
                def.columns.iter().any(|c| {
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
        tx.undo.push(UndoOp::RestoreTable { def, heap });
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
        let (old_def, old_heap) = old.into_parts();
        let mut heap = old_heap.clone();
        apply_rewrite(&mut heap, &rewrite);
        heap.indexes.clear();
        for idx in &def.indexes {
            heap.add_index(idx.columns.clone());
        }
        self.names.remove(&old_def.name);
        self.names.insert(def.name.clone(), oid);
        tx.undo.push(UndoOp::RestoreTable { def: old_def, heap: old_heap });
        tx.redo.push(WalOp::AlterTable { def: def.clone(), rewrite });
        self.relations.insert(oid, Relation::new(def, heap));
        tx.wrote = true;
        Ok(())
    }

    /// Verify a new unique index can be built (no duplicate live keys).
    pub fn check_unique_buildable(&self, oid: Oid, cols: &[usize], name: &str) -> Result<()> {
        let rel = self.rel(oid)?;
        let mut seen: BTreeMap<Key, ()> = BTreeMap::new();
        for t in rel.heap().tuples.values() {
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
        new_heap.next_tid = rel.heap_mut().next_tid;
        let old_heap = std::mem::replace(rel.heap_mut(), new_heap);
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
        if self.is_read_only() {
            return Err(read_only_error("nextval()"));
        }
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
        if self.is_read_only() {
            return Err(read_only_error("setval()"));
        }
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
        if !self.xact.get_mut().unwrap_or_else(|p| p.into_inner()).active.is_empty() {
            return;
        }
        for rel in self.relations.values_mut() {
            let rel = rel.heap_mut();
            let dead: Vec<Tid> = rel
                .tuples
                .iter()
                .filter(|(_, t)| mvcc::dead_for_all(t, &self.clog))
                .map(|(tid, _)| tid)
                .collect();
            rel.remove_tuples(&dead);
            // freeze survivors
            for t in rel.tuples.values_mut() {
                t.xmin = FROZEN_XID;
                t.xmax = INVALID_XID;
            }
            // Without a WAL nothing refers to tids once every transaction
            // has ended, so the empty slots can be reclaimed here; with a
            // WAL this is done at checkpoint.
            if self.store.is_none() && rel.tuples.holes() > rel.tuples.len() + 1024 {
                rel.compact();
            }
        }
        self.clog.forget_all_finished();
        *self.dead_tuples.get_mut() = 0;
    }

    /// Write a consistent image of the database and truncate the WAL,
    /// cleanup included (`checkpoint_deferred` leaves that to the caller).
    pub fn checkpoint(&mut self) -> Result<()> {
        self.wait_for_cleanups();
        if let Some(cleanup) = self.checkpoint_deferred()? {
            cleanup.run();
        }
        Ok(())
    }

    /// Wait for the cleanups of earlier checkpoints still running.
    pub fn wait_for_cleanups(&self) {
        for h in self.take_cleanups() {
            let _ = h.join();
        }
    }

    /// The cleanups of earlier checkpoints still running, to wait for
    /// without holding the storage.
    pub fn take_cleanups(&self) -> Vec<std::thread::JoinHandle<()>> {
        std::mem::take(&mut *self.cleanups.lock().unwrap_or_else(|p| p.into_inner()))
    }

    /// Write a consistent image of the database and truncate the WAL in
    /// memory; returns what is left to write and delete, to run without
    /// holding the storage. None without a store, or on a replica.
    pub fn checkpoint_deferred(&mut self) -> Result<Option<CheckpointCleanup>> {
        let (Some(store), Some(flusher)) = (self.store.clone(), self.flusher.clone()) else {
            return Ok(None); // in memory, or a replica
        };
        if !self.xact.get_mut().unwrap_or_else(|p| p.into_inner()).active.is_empty() {
            return Err(PgError::new("55000", "cannot checkpoint while transactions are running"));
        }
        flusher.flush_all()?;
        if flusher.is_fenced() {
            return Err(fenced_error());
        }
        self.vacuum();
        // Tuple ids normally stay as they are, so replicas can continue
        // through this checkpoint with the WAL. Once removed versions leave
        // many empty slots, the image is written with tids renumbered 0..n
        // (the in-memory heaps are renumbered the same way once the new
        // control record is in place) and the tid epoch changes, which makes
        // replicas reload.
        let renumber = self.relations.values().any(|r| {
            let t = &r.heap().tuples;
            t.holes() > t.len().max(SEGMENT_TUPLES)
        });
        let tid_epoch = if renumber { self.tid_epoch.wrapping_add(1) % UNKNOWN_EPOCH } else { self.tid_epoch };
        let generation = self.checkpoint_gen.load(AtomicOrdering::Relaxed) + 1;
        let base = format!("{BASE_PREFIX}{generation}-{:016x}", unique_id());
        let mut rels: Vec<&Relation> = self.relations.values().collect();
        rels.sort_by_key(|r| r.def.oid);
        // Ranges whose tuples did not change since the last checkpoint keep
        // its objects; only the others are encoded, and of those only the
        // objects whose bytes differ are written. (Debug builds encode the
        // clean ranges too, to check that they did not change.)
        let previous = |r: usize| if renumber { None } else { self.segment_objects.get(&rels[r].def.oid) };
        let wanted = |r: usize, range: u64| {
            previous(r).is_none() || cfg!(debug_assertions) || rels[r].heap().tuples.range_dirty(range as usize)
        };
        let encoded = encode_heaps(&rels, renumber, &self.segment_hasher, wanted)?;
        let mut heaps: Vec<(String, &[u8])> = Vec::new();
        let mut objects: HashMap<Oid, RangeObjects> = HashMap::new();
        for (r, (rel, ranges)) in rels.iter().zip(&encoded).enumerate() {
            let tuples = &rel.heap().tuples;
            let old = previous(r);
            let mut table = RangeObjects::new();
            let mut fresh = 0;
            for (range, pieces) in ranges {
                let prev = old.and_then(|o| o.get(range));
                if old.is_some() && !tuples.range_dirty(*range as usize) {
                    let hashes = |p: &[(u128, Vec<u8>)]| p.iter().map(|o| o.0).collect::<Vec<_>>();
                    debug_assert_eq!(
                        prev.map(|p| p.iter().map(|o| o.0).collect::<Vec<_>>()).unwrap_or_default(),
                        hashes(pieces),
                        "tid range {range} of table {} changed without being marked dirty",
                        rel.def.name
                    );
                    continue; // kept below
                }
                let mut objs = Vec::with_capacity(pieces.len());
                for (n, (hash, data)) in pieces.iter().enumerate() {
                    let key = match prev.and_then(|p| p.get(n)) {
                        Some((h, key)) if h == hash => key.clone(),
                        _ => {
                            let key = segment_key(&base, rel.def.oid, fresh);
                            fresh += 1;
                            heaps.push((key.clone(), data));
                            key
                        }
                    };
                    objs.push((*hash, key));
                }
                if !objs.is_empty() {
                    table.insert(*range, objs);
                }
            }
            if let Some(old) = old {
                for (range, objs) in old {
                    if !tuples.range_dirty(*range as usize) {
                        table.insert(*range, objs.clone());
                    }
                }
            }
            objects.insert(rel.def.oid, table);
        }
        let table_keys: Vec<Vec<String>> =
            rels.iter().map(|r| objects[&r.def.oid].values().flatten().map(|(_, key)| key.clone()).collect()).collect();
        put_many(store.as_ref(), &heaps)?;
        let written: Vec<String> = heaps.into_iter().map(|(k, _)| k).collect();
        drop(encoded);
        let redo_lsn = flusher.last_lsn();
        // control record: magic, version, generation, redo lsn, next oid,
        // base location, tid epoch, catalog, sequences, crc
        let mut e = Enc::new();
        e.buf.extend_from_slice(MAGIC);
        e.u32(FORMAT_VERSION);
        e.u64(generation);
        e.u64(redo_lsn);
        e.u32(self.next_oid);
        e.str(&base);
        e.u64(tid_epoch);
        e.u32(rels.len() as u32);
        for (r, keys) in rels.iter().zip(&table_keys) {
            r.def.encode(&mut e);
            let heap = r.heap();
            e.u64(if renumber { heap.tuples.len() as u64 } else { heap.next_tid });
            e.u32(keys.len() as u32);
            e.u64(heap.tuples.len() as u64);
            for key in keys {
                e.str(key);
            }
        }
        e.u32(self.sequences.lock().unwrap().len() as u32);
        for (n, s) in self.sequences.lock().unwrap().iter() {
            e.str(n);
            e.i64(s.last_value);
            e.u8(s.is_called as u8);
        }
        let crc = crc32(&e.buf);
        e.u32(crc);
        if !put_new_checked(store.as_ref(), &control_key(generation), &e.buf)? {
            // another server checkpointed this generation: it is the primary now
            for key in &written {
                let _ = store.delete(key);
            }
            flusher.fence();
            return Err(fenced_error());
        }
        // WAL records from here on must use the tids of the new image.
        // (Replicas therefore reload when the tid epoch changes.)
        if renumber {
            for rel in self.relations.values_mut() {
                let heap = rel.heap_mut();
                if heap.tuples.holes() > 0 || heap.next_tid != heap.tuples.len() as Tid {
                    heap.compact();
                }
            }
        }
        // memory now matches the image, range by range
        for rel in self.relations.values_mut() {
            rel.heap_mut().tuples.clear_dirty();
        }
        self.tid_epoch = tid_epoch;
        *self.checkpoint_gen.get_mut() = generation;
        self.segment_objects = objects;
        *self.applied_lsn.get_mut() = redo_lsn;
        // Everything up to redo_lsn is now in the checkpoint.
        let wal = flusher.truncate(redo_lsn)?;
        *self.wal_size.get_mut() = 0;
        if store.local_dir().is_none() {
            // Mark the checkpoint in the WAL before anything else is
            // written (we hold the storage exclusively), so replicas that
            // follow the WAL object by object see a new tid epoch in time.
            let seq = flusher.append(encode_payload(&[self.wal_mark()]));
            if let Err(e) = flusher.flush_upto(seq) {
                flusher.retain_again(wal);
                return Err(e);
            }
            *self.wal_marks.get_mut() = true;
        }
        Ok(Some(CheckpointCleanup {
            store,
            flusher,
            hinted: self.hinted.clone(),
            generation,
            control: e.buf,
            wal,
            referenced: table_keys.into_iter().flatten().collect(),
        }))
    }

    fn load_checkpoint(&mut self, c: CheckpointInfo) -> Result<()> {
        self.next_oid = c.next_oid;
        let defs = c.tables.into_iter().map(|(def, next_tid, keys, _)| (def, next_tid, keys)).collect();
        // A primary remembers the image's objects so that its first
        // checkpoint already writes only what changed (a replica never
        // checkpoints, and skips hashing on its cold start).
        let hasher = (!self.read_only && c.ranged).then_some(&self.segment_hasher);
        let (heaps, objects) = load_heaps(self.store.as_ref().unwrap().as_ref(), defs, hasher)?;
        self.segment_objects = objects;
        for (def, heap) in heaps {
            self.names.insert(def.name.clone(), def.oid);
            self.relations.insert(def.oid, Relation::new(def, heap));
        }
        let mut seqs = self.sequences.lock().unwrap();
        for (name, seq) in c.sequences {
            seqs.insert(name, seq);
        }
        drop(seqs);
        // Images before format 4 were always renumbered: one loaded from
        // such a checkpoint matches its tids, so epoch 0 is right for it.
        self.tid_epoch = c.tid_epoch.unwrap_or(0);
        *self.wal_marks.get_mut() = c.marks;
        *self.checkpoint_gen.get_mut() = c.generation;
        *self.applied_lsn.get_mut() = c.redo_lsn;
        Ok(())
    }

    // ------------------------------------------------------------ WAL

    /// Queue a WAL record (not yet durable); returns its flush ticket.
    fn write_wal(&self, ops: &[WalOp]) -> Result<Option<(Arc<WalFlusher>, u64)>> {
        let Some(f) = self.flusher.as_ref() else {
            return Ok(None);
        };
        let payload = encode_payload(ops);
        self.wal_size.fetch_add(payload.len() as u64 + 16, AtomicOrdering::Relaxed);
        let seq = f.append(payload);
        Ok(Some((f.clone(), seq)))
    }

    fn redo(&mut self, op: WalOp) {
        match op {
            WalOp::Insert { oid, tid, values } => {
                if let Some(r) = self.relations.get_mut(&oid) {
                    r.heap_mut().remove_tuple(tid);
                    r.heap_mut().insert_tuple(tid, frozen(values));
                }
            }
            WalOp::Delete { oid, tid } => {
                if let Some(r) = self.relations.get_mut(&oid) {
                    r.heap_mut().remove_tuple(tid);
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
                self.relations.insert(def.oid, Relation::new(def, heap));
            }
            WalOp::DropTable(oid) => {
                if let Some(r) = self.relations.remove(&oid) {
                    self.names.remove(&r.def.name);
                }
            }
            WalOp::AlterTable { def, rewrite } => {
                if let Some(mut r) = self.relations.remove(&def.oid) {
                    self.names.remove(&r.def.name);
                    apply_rewrite(r.heap_mut(), &rewrite);
                    r.heap_mut().indexes.clear();
                    for idx in &def.indexes {
                        r.heap_mut().add_index(idx.columns.clone());
                        self.next_oid = self.next_oid.max(idx.oid + 1);
                    }
                    self.names.insert(def.name.clone(), def.oid);
                    r.def = def;
                    self.relations.insert(r.def.oid, r);
                }
            }
            WalOp::Truncate(oid) => {
                if let Some(r) = self.relations.get_mut(&oid) {
                    let next = r.heap_mut().next_tid;
                    let mut h = Heap::default();
                    for idx in &r.def.indexes {
                        h.add_index(idx.columns.clone());
                    }
                    h.next_tid = next;
                    *r.heap_mut() = h;
                }
            }
            WalOp::SetSequence { name, last_value, is_called } => {
                self.sequences.lock().unwrap().insert(name, Sequence { last_value, is_called });
            }
            WalOp::DropSequence(name) => {
                self.sequences.lock().unwrap().remove(&name);
            }
            WalOp::Mark { .. } => {}
        }
    }

    pub fn new_index_def(&mut self, name: String, columns: Vec<usize>, unique: bool, primary: bool, constraint: bool) -> IndexDef {
        IndexDef { oid: self.alloc_oid(), name, columns, unique, primary, constraint }
    }
}

fn undo_tuple(heap: &mut Heap, op: UndoOp) {
    match op {
        UndoOp::Insert { tid, .. } => {
            heap.remove_tuple(tid);
        }
        UndoOp::SetXmax { tid, old_xmax, old_cmax, .. } => {
            if let Some(t) = heap.tuples.get_mut(&tid) {
                t.xmax = old_xmax;
                t.cmax = old_cmax;
            }
        }
        _ => {}
    }
}

fn frozen(values: Vec<Value>) -> Tuple {
    Tuple { xmin: FROZEN_XID, xmax: INVALID_XID, cmin: 0, cmax: 0, values }
}

fn apply_rewrite(heap: &mut Heap, rw: &Rewrite) {
    match rw {
        Rewrite::None => {}
        Rewrite::AddColumn(v) => {
            heap.tuples.mark_all_dirty();
            for t in heap.tuples.values_mut() {
                t.values.push(v.clone());
            }
        }
        Rewrite::DropColumn(i) => {
            heap.tuples.mark_all_dirty();
            for t in heap.tuples.values_mut() {
                if *i < t.values.len() {
                    t.values.remove(*i);
                }
            }
        }
    }
}

/// Encode the heap images of a checkpoint (tids renumbered 0..n, as the
/// in-memory heaps are renumbered once the control record is in place):
/// the segments of each relation, at least one even for an empty table.
/// Encoded tid ranges of one table: (range, objects as (hash, bytes)).
type EncodedRanges = Vec<(u64, Vec<(u128, Vec<u8>)>)>;

/// Encode the tid ranges of the heaps that `wanted` (table, range) selects
/// as segment images, with tids as in memory or, with `renumber`,
/// renumbered 0..n in tid order (what `Heap::compact` does). A segment
/// holds the tuples of one range of `SEGMENT_TUPLES` tids, so a change
/// touches only the segments of its tids; ranges are encoded on all CPUs,
/// which keeps the stop-the-world pause of a checkpoint short. An empty
/// range has no objects.
fn encode_heaps(rels: &[&Relation], renumber: bool, hasher: &SegmentHasher, wanted: impl Fn(usize, u64) -> bool) -> Result<Vec<EncodedRanges>> {
    let renumbered: Vec<Vec<&[Value]>> = if renumber {
        rels.iter().map(|r| r.heap().tuples.values().map(|t| t.values.as_slice()).collect()).collect()
    } else {
        Vec::new()
    };
    let mut jobs = Vec::new();
    for (r, rel) in rels.iter().enumerate() {
        let (lo, hi) = if renumber { (0, renumbered[r].len()) } else { rel.heap().tuples.slot_bounds() };
        for range in lo / SEGMENT_TUPLES..hi.div_ceil(SEGMENT_TUPLES) {
            if wanted(r, range as u64) {
                jobs.push((r, range));
            }
        }
    }
    let encoded = par::map(jobs, |(r, range)| {
        let lo = range * SEGMENT_TUPLES;
        let data = if renumber {
            let rows = &renumbered[r];
            let hi = (lo + SEGMENT_TUPLES).min(rows.len());
            Heap::encode_pages(rows[lo..hi].iter().enumerate().map(|(i, v)| ((lo + i) as Tid, *v)))?
        } else {
            let tuples = rels[r].heap().tuples.slot_range_tid(lo, lo + SEGMENT_TUPLES);
            Heap::encode_pages(tuples.map(|(tid, t)| (tid, t.values.as_slice())))?
        };
        // pages are self-contained, so a big range splits at any page boundary
        let pieces: Vec<(u128, Vec<u8>)> = data.chunks(SEGMENT_BYTES).map(|c| (hasher.hash(c), c.to_vec())).collect();
        Ok::<_, PgError>((r, range as u64, pieces))
    });
    let mut out: Vec<EncodedRanges> = vec![Vec::new(); rels.len()];
    for piece in encoded {
        let (r, range, pieces) = piece?;
        out[r].push((range, pieces));
    }
    for ranges in &mut out {
        ranges.sort_by_key(|(range, _)| *range);
    }
    Ok(out)
}

/// Fetch and rebuild the heaps of a checkpoint. This is most of what a new
/// server (a replica being added, or a primary taking over) does before it
/// can serve, so it runs as one pipeline instead of stage after stage:
/// segment objects are fetched concurrently, each is decoded on a CPU
/// worker as soon as it arrives, a table is assembled as soon as its last
/// segment is decoded, and its indexes are bulk-built (one job each) while
/// the other tables are still downloading. The time to become ready is then
/// about the download plus the work on the last table, not the sum of the
/// download, the decode and the index builds of everything.
/// With `hasher` (a primary loading a format 6 image, whose segments each
/// hold one tid range), also returns the objects of each table by range,
/// for `Storage::segment_objects`.
#[allow(clippy::type_complexity)]
fn load_heaps(
    store: &dyn BlobStore,
    defs: Vec<(TableDef, u64, Vec<String>)>,
    hasher: Option<&SegmentHasher>,
) -> Result<(Vec<(TableDef, Heap)>, HashMap<Oid, RangeObjects>)> {
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Condvar, Mutex};

    /// Tuples decoded from one segment: consecutive slots from a first tid.
    type Run = (Tid, Vec<Option<Tuple>>, usize);
    enum Job {
        Decode(usize, Vec<u8>),
        /// table, index number, whether to build from the whole table
        Index(usize, usize, bool),
    }
    #[derive(Default)]
    struct Rel {
        runs: Vec<Run>,
        /// Unordered tuples, for a segment whose tids are not increasing
        /// (not written by current checkpoints; kept for safety).
        loose: Vec<(Tid, Tuple)>,
        /// Per index, the sorted keys of each run (by the run's first tid).
        parts: Vec<Vec<(Tid, heap::IndexPart)>>,
        segments_left: usize,
        tuples: Option<Arc<heap::TupleMap>>,
        indexes: Vec<Option<heap::BTreeIndex>>,
    }
    struct Queue {
        jobs: VecDeque<Job>,
        /// Jobs not yet finished: one per segment and per index.
        left: usize,
        error: Option<PgError>,
    }

    let mut keys = Vec::new();
    let mut owner = Vec::new();
    for (r, (_, _, segments)) in defs.iter().enumerate() {
        for key in segments {
            keys.push(key.clone());
            owner.push(r);
        }
    }
    // (segment number, tid range or None if it spans several, hash)
    let seen: Mutex<Vec<(usize, Option<u64>, u128)>> = Mutex::new(Vec::new());
    let n_indexes: usize = defs.iter().map(|(d, ..)| d.indexes.len()).sum();
    let rels: Vec<Mutex<Rel>> = defs
        .iter()
        .map(|(def, _, segments)| {
            Mutex::new(Rel {
                segments_left: segments.len(),
                parts: def.indexes.iter().map(|_| Vec::new()).collect(),
                indexes: def.indexes.iter().map(|_| None).collect(),
                ..Default::default()
            })
        })
        .collect();
    let queue = Mutex::new(Queue { jobs: VecDeque::new(), left: keys.len() + n_indexes, error: None });
    let wake = Condvar::new();
    let stop = AtomicBool::new(false);
    let fail = |e: PgError| {
        let mut q = queue.lock().unwrap();
        q.error.get_or_insert(e);
        stop.store(true, AtomicOrdering::Relaxed);
        wake.notify_all();
    };

    // Called once all of a table's segments are decoded (with its lock,
    // which is released while the tuple map is assembled). Normally each
    // index is merged from the keys sorted per segment, so its job is queued
    // first and runs alongside the assembly.
    let finish = |r: usize, mut rel: std::sync::MutexGuard<'_, Rel>| {
        let mut runs = std::mem::take(&mut rel.runs);
        let mut loose = std::mem::take(&mut rel.loose);
        runs.sort_by_key(|run| run.0);
        let disjoint = runs.windows(2).all(|w| w[0].0 + w[0].1.len() as Tid <= w[1].0);
        let whole = !(disjoint && loose.is_empty());
        let queue_indexes = || {
            if !defs[r].0.indexes.is_empty() {
                let mut q = queue.lock().unwrap();
                q.jobs.extend((0..defs[r].0.indexes.len()).map(|i| Job::Index(r, i, whole)));
                wake.notify_all();
            }
        };
        if !whole {
            queue_indexes();
        }
        drop(rel);
        let tuples = if whole {
            // overlapping or unordered segments (not written by current
            // checkpoints): sort everything by tid, index the whole table
            for run in runs {
                let first = run.0;
                loose.extend(run.1.into_iter().enumerate().filter_map(|(i, t)| t.map(|t| (first + i as Tid, t))));
            }
            loose.sort_by_key(|(tid, _)| *tid);
            loose.dedup_by_key(|(tid, _)| *tid);
            let n = loose.len();
            heap::TupleMap::from_sorted(loose.into_iter(), n)
        } else {
            heap::TupleMap::from_runs(runs).expect("runs are disjoint")
        };
        rels[r].lock().unwrap().tuples = Some(Arc::new(tuples));
        if whole {
            queue_indexes();
        }
    };
    for r in 0..rels.len() {
        let rel = rels[r].lock().unwrap();
        if rel.segments_left == 0 {
            finish(r, rel);
        }
    }

    let run_job = |job: Job| -> Result<()> {
        match job {
            Job::Decode(k, data) => {
                let r = owner[k];
                let decoded = Heap::decode_pages(&data, &keys[k])?;
                if let Some(h) = hasher {
                    let hash = h.hash(&data);
                    let range = |tid: Tid| tid / SEGMENT_TUPLES as Tid;
                    let r = match (decoded.first(), decoded.last()) {
                        (Some(a), Some(b)) if range(a.0) == range(b.0) => Some(range(a.0)),
                        _ => None,
                    };
                    seen.lock().unwrap().push((k, r, hash));
                }
                drop(data);
                // build the run before taking the table's lock
                let run = if !decoded.is_empty() && decoded.windows(2).all(|w| w[0].0 < w[1].0) {
                    let first = decoded[0].0;
                    let live = decoded.len();
                    let mut slots: Vec<Option<Tuple>> = Vec::with_capacity((decoded[live - 1].0 - first) as usize + 1);
                    for (tid, v) in decoded {
                        slots.resize_with((tid - first) as usize, || None);
                        slots.push(Some(frozen(v)));
                    }
                    // sort this run's index keys here too, so that building
                    // an index is only a merge once the table is complete
                    let parts: Vec<heap::IndexPart> = defs[r]
                        .0
                        .indexes
                        .iter()
                        .map(|idx| {
                            let tuples = slots.iter().enumerate().filter_map(|(i, t)| t.as_ref().map(|t| (first + i as Tid, t.values.as_slice())));
                            heap::IndexPart::sorted(&idx.columns, tuples)
                        })
                        .collect();
                    Ok(((first, slots, live), parts))
                } else {
                    Err(decoded)
                };
                let mut rel = rels[r].lock().unwrap();
                match run {
                    Ok((run, parts)) => {
                        let first = run.0;
                        rel.runs.push(run);
                        for (i, p) in parts.into_iter().enumerate() {
                            rel.parts[i].push((first, p));
                        }
                    }
                    Err(decoded) => rel.loose.extend(decoded.into_iter().map(|(tid, v)| (tid, frozen(v)))),
                }
                rel.segments_left -= 1;
                if rel.segments_left == 0 {
                    finish(r, rel);
                }
            }
            Job::Index(r, i, whole) => {
                let columns = defs[r].0.indexes[i].columns.clone();
                let idx = if whole {
                    let tuples = rels[r].lock().unwrap().tuples.clone().expect("assembled before its indexes");
                    heap::BTreeIndex::build(columns, tuples.iter().map(|(tid, t)| (tid, t.values.as_slice())))
                } else {
                    let mut parts = std::mem::take(&mut rels[r].lock().unwrap().parts[i]);
                    parts.sort_by_key(|p| p.0);
                    heap::BTreeIndex::from_parts(columns, parts.into_iter().map(|p| p.1).collect())
                };
                rels[r].lock().unwrap().indexes[i] = Some(idx);
            }
        }
        Ok(())
    };

    std::thread::scope(|scope| {
        for _ in 0..par::workers() {
            scope.spawn(|| loop {
                let job = {
                    let mut q = queue.lock().unwrap();
                    loop {
                        if q.error.is_some() || q.left == 0 {
                            return;
                        }
                        if let Some(job) = q.jobs.pop_front() {
                            break job;
                        }
                        q = wake.wait(q).unwrap();
                    }
                };
                // a panicking job must not leave the other workers waiting
                let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_job(job)))
                    .unwrap_or_else(|_| Err(PgError::new("XX000", "internal error while loading a checkpoint")));
                match done {
                    Ok(()) => {
                        let mut q = queue.lock().unwrap();
                        q.left -= 1;
                        if q.left == 0 {
                            wake.notify_all();
                        }
                    }
                    Err(e) => fail(e),
                }
            });
        }
        blob::get_each(store, &keys, &stop, |k, fetched| match fetched {
            Ok(Some(data)) => {
                let mut q = queue.lock().unwrap();
                q.jobs.push_back(Job::Decode(k, data));
                wake.notify_one();
            }
            Ok(None) => fail(PgError::new("XX001", format!("could not read heap \"{}\": not found", keys[k]))),
            Err(e) => fail(e),
        });
    });
    if let Some(e) = queue.into_inner().unwrap().error {
        return Err(e);
    }
    let defs_oid: Vec<Oid> = defs.iter().map(|(def, ..)| def.oid).collect();
    let heaps = defs
        .into_iter()
        .zip(rels)
        .map(|((def, next_tid, _), rel)| {
            let rel = rel.into_inner().unwrap();
            let tuples = Arc::try_unwrap(rel.tuples.expect("every table assembled")).unwrap_or_else(|_| unreachable!("index builds finished"));
            let mut heap = Heap { tuples, indexes: rel.indexes.into_iter().map(|i| i.expect("every index built")).collect(), ..Default::default() };
            heap.next_tid = (heap.tuples.slot_bounds().1 as Tid).max(next_tid);
            (def, heap)
        })
        .collect();
    let mut seen = seen.into_inner().unwrap();
    seen.sort_by_key(|s| s.0);
    let mut objects: HashMap<Oid, RangeObjects> = HashMap::new();
    let mut unusable = HashSet::new();
    for (k, range, hash) in seen {
        let oid = defs_oid[owner[k]];
        match range {
            Some(range) => objects.entry(oid).or_default().entry(range).or_default().push((hash, keys[k].clone())),
            None => {
                unusable.insert(oid);
            }
        }
    }
    if hasher.is_some() {
        // a table with no segments at all is empty: nothing to write either
        for oid in &defs_oid {
            objects.entry(*oid).or_default();
        }
    }
    objects.retain(|oid, _| !unusable.contains(oid));
    Ok((heaps, objects))
}

/// Generation and key of the newest control record (one LIST).
fn newest_control(store: &dyn BlobStore) -> Result<Option<(u64, String)>> {
    Ok(store
        .list(CONTROL_PREFIX)?
        .into_iter()
        .filter_map(|k| Some((k.strip_prefix(CONTROL_PREFIX)?.parse::<u64>().ok()?, k)))
        .max())
}

/// The newest checkpoint control record, verified. With `hint`, the copy
/// under `CONTROL_HINT` is tried first (one GET); it may be a little
/// stale, which a replica tolerates (it follows the WAL from there).
fn find_control(store: &dyn BlobStore, hint: bool) -> Result<Option<Control>> {
    if hint {
        if let Some(c) = store.get(CONTROL_HINT)?.and_then(|data| verify_control(data).ok()) {
            return Ok(Some(c));
        }
    }
    let newest = newest_control(store)?;
    let data = match &newest {
        Some((_, key)) => store
            .get(key)?
            .ok_or_else(|| PgError::new("XX001", format!("control record \"{key}\" disappeared while reading it")))?,
        None => match store.get(LEGACY_CONTROL)? {
            Some(d) => d,
            None => return Ok(None),
        },
    };
    verify_control(data).map(Some)
}

fn verify_control(data: Vec<u8>) -> Result<Control> {
    if data.len() < 12 || &data[..4] != MAGIC {
        return Err(PgError::new("XX001", "invalid control file"));
    }
    let (body, crc) = data.split_at(data.len() - 4);
    if crc32(body) != u32::from_le_bytes(crc.try_into().unwrap()) {
        return Err(PgError::new("XX001", "incorrect checksum in control file"));
    }
    let mut d = Dec::new(&body[4..]);
    let version = d.u32()?;
    if !(1..=FORMAT_VERSION).contains(&version) {
        return Err(PgError::new("XX001", format!("unsupported data format version {version}")));
    }
    let generation = d.u64()?;
    Ok(Control { generation, data })
}

/// Read the WAL records after `after_lsn`. For a local directory with
/// `repair`, a torn record at the end of the file (a crash mid-write; that
/// transaction never committed) is cut off.
fn read_wal(store: &dyn BlobStore, after_lsn: u64, repair: bool) -> Result<WalRead> {
    let mut out = WalRead { records: Vec::new(), segments: Vec::new(), file_len: 0, redo_lsn: after_lsn };
    let push = |out: &mut WalRead, lsn: u64, payload: &[u8]| -> Result<()> {
        if lsn > after_lsn {
            out.records.push((lsn, decode_payload(payload)?));
        }
        Ok(())
    };
    if let Some(dir) = store.local_dir() {
        let path = dir.join(WAL_FILE);
        let data = match std::fs::read(&path) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e.into()),
        };
        let (frames, valid_end) = parse_frames(&data);
        for (lsn, payload) in frames {
            push(&mut out, lsn, payload)?;
        }
        if repair && valid_end < data.len() {
            // discard the torn tail so later appends start at a record boundary
            let f = OpenOptions::new().write(true).open(&path)?;
            f.set_len(valid_end as u64)?;
            f.sync_all()?;
        }
        out.file_len = valid_end as u64;
        return Ok(out);
    }
    let keys: Vec<(u64, String)> = store.list(WAL_PREFIX)?.into_iter().filter_map(|k| Some((wal_key_lsn(&k)?, k))).collect();
    // Each object holds whole batches, and recovery / replicas always stop
    // at an object boundary: objects starting at or before `after_lsn` are
    // already reflected.
    let wanted: Vec<String> = keys.iter().filter(|(first, _)| *first > after_lsn).map(|(_, k)| k.clone()).collect();
    let fetched = get_many(store, &wanted)?;
    let mut fetched = wanted.iter().zip(fetched);
    for (i, (first, key)) in keys.iter().enumerate() {
        if *first <= after_lsn {
            let last = keys.get(i + 1).map(|(n, _)| n - 1).unwrap_or(after_lsn).min(after_lsn);
            out.segments.push(Segment { key: key.clone(), first: *first, last });
            continue;
        }
        let (_, data) = fetched.next().expect("fetched every wanted key");
        let data = data.ok_or_else(|| PgError::new("XX001", format!("WAL object \"{key}\" disappeared while reading it")))?;
        let (frames, valid_end) = parse_frames(&data);
        if valid_end != data.len() || frames.is_empty() || frames[0].0 != *first {
            return Err(PgError::new("XX001", format!("invalid WAL object \"{key}\"")));
        }
        let last = frames.last().unwrap().0;
        for (lsn, payload) in frames {
            push(&mut out, lsn, payload)?;
        }
        out.segments.push(Segment { key: key.clone(), first: *first, last });
    }
    Ok(out)
}

fn encode_payload(ops: &[WalOp]) -> Vec<u8> {
    let mut e = Enc::new();
    e.u32(ops.len() as u32);
    for op in ops {
        encode_op(&mut e, op);
    }
    e.buf
}

fn decode_payload(payload: &[u8]) -> Result<Vec<WalOp>> {
    let mut d = Dec::new(payload);
    let n = d.u32()?;
    let mut ops = Vec::with_capacity(n as usize);
    for _ in 0..n {
        ops.push(decode_op(&mut d)?);
    }
    Ok(ops)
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
        WalOp::Mark { generation, tid_epoch, tables } => {
            e.u8(9);
            e.u64(*generation);
            e.u64(*tid_epoch);
            e.u32(tables.len() as u32);
            for &(oid, columns, indexes, tuples) in tables {
                e.u32(oid);
                e.u32(columns);
                e.u32(indexes);
                e.u64(tuples);
            }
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
        9 => {
            let generation = d.u64()?;
            let tid_epoch = d.u64()?;
            let n = d.u32()?;
            let mut tables = Vec::with_capacity(n.min(1 << 16) as usize);
            for _ in 0..n {
                tables.push((d.u32()?, d.u32()?, d.u32()?, d.u64()?));
            }
            WalOp::Mark { generation, tid_epoch, tables }
        }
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

fn conflict_error(tx: &Transaction) -> PgError {
    if tx.repeatable {
        PgError::new("40001", "could not serialize access due to concurrent update")
    } else {
        PgError::retry()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{Engine, Session};
    use blob::MemStore;

    fn rows(s: &mut Session, sql: &str) -> Vec<String> {
        let r = s.execute(sql).pop().unwrap().unwrap();
        r.rows.iter().map(|row| row.iter().map(|v| v.to_text()).collect::<Vec<_>>().join("|")).collect()
    }

    /// Rewrite the newest control record in format 2 (one heap object per
    /// table, no segment counts), as servers before format 3 wrote it.
    fn downgrade_to_v2(store: &dyn BlobStore) {
        let (_, key) = newest_control(store).unwrap().unwrap();
        let data = store.get(&key).unwrap().unwrap();
        let body = &data[4..data.len() - 4];
        let mut d = Dec::new(body);
        let mut e = Enc::new();
        e.buf.extend_from_slice(MAGIC);
        assert_eq!(d.u32().unwrap(), FORMAT_VERSION);
        e.u32(2);
        e.u64(d.u64().unwrap());
        e.u64(d.u64().unwrap());
        e.u32(d.u32().unwrap());
        e.str(&d.str().unwrap());
        d.u64().unwrap(); // tid epoch (format 4)
        let n = d.u32().unwrap();
        e.u32(n);
        for _ in 0..n {
            TableDef::decode(&mut d).unwrap().encode(&mut e);
            e.u64(d.u64().unwrap());
            assert_eq!(d.u32().unwrap(), 1, "a table small enough for one object");
            d.u64().unwrap(); // live tuples (format 4)
            d.str().unwrap(); // segment key (format 6): `<base>/<oid>` here
        }
        let rest = &body[body.len() - d.remaining()..];
        e.buf.extend_from_slice(rest);
        let crc = crc32(&e.buf);
        e.u32(crc);
        store.put(&key, &e.buf).unwrap();
    }

    #[test]
    fn reads_format_2_checkpoints() {
        let store: Arc<dyn BlobStore> = Arc::new(MemStore::default());
        let primary = Engine::open_store(store.clone()).unwrap();
        let mut s = Session::new(primary.clone());
        for r in s.execute(
            "create table t (id serial primary key, v text); create index t_v on t (v);
             insert into t (v) values ('a'), ('b'), (null), ('b'); delete from t where id = 2",
        ) {
            r.unwrap();
        }
        drop(s);
        primary.checkpoint().unwrap();
        drop(primary);
        downgrade_to_v2(store.as_ref());
        let replica = Engine::open_replica(store.clone(), None).unwrap();
        let mut r = Session::new(replica);
        assert_eq!(rows(&mut r, "select id, v from t where v = 'b'"), vec!["4|b"]);
        let primary = Engine::open_store(store.clone()).unwrap();
        let mut s = Session::new(primary);
        assert_eq!(rows(&mut s, "select id, v from t order by id"), vec!["1|a", "3|", "4|b"]);
        assert_eq!(rows(&mut s, "insert into t (v) values ('c') returning id"), vec!["5"]);
    }

    #[test]
    fn bulk_built_index_matches_inserts() {
        let tuples: Vec<Vec<Value>> = (0..5000)
            .map(|i| {
                let k = match i % 7 {
                    0 => Value::Null,
                    1 => Value::Text(format!("t{}", i % 13)),
                    _ => Value::Int(i % 101),
                };
                vec![k, Value::Int(i % 3)]
            })
            .collect();
        for cols in [vec![0], vec![1, 0], vec![0, 1]] {
            let mut one = heap::BTreeIndex::new(cols.clone());
            for (tid, v) in tuples.iter().enumerate() {
                one.insert(v, tid as Tid);
            }
            let bulk = heap::BTreeIndex::build(cols.clone(), tuples.iter().enumerate().map(|(t, v)| (t as Tid, v.as_slice())));
            assert_eq!(format!("{one:?}"), format!("{bulk:?}"), "{cols:?}");
            // a cold start sorts each segment's keys on its own and merges
            let parts: Vec<heap::IndexPart> = tuples
                .chunks(613)
                .enumerate()
                .map(|(n, chunk)| {
                    let first = (n * 613) as Tid;
                    heap::IndexPart::sorted(&cols, chunk.iter().enumerate().map(|(i, v)| (first + i as Tid, v.as_slice())))
                })
                .collect();
            let merged = heap::BTreeIndex::from_parts(cols.clone(), parts);
            assert_eq!(format!("{one:?}"), format!("{merged:?}"), "{cols:?}");
        }
    }

    #[test]
    fn tuple_map_from_runs() {
        let t = |i: i64| Some(frozen(vec![Value::Int(i)]));
        // runs out of order, with gaps between and inside them
        let runs = vec![(10, vec![t(10), None, t(12)], 2), (0, vec![None, t(1)], 1), (5, vec![], 0)];
        let map = heap::TupleMap::from_runs(runs).unwrap();
        let got: Vec<(Tid, String)> = map.iter().map(|(tid, t)| (tid, format!("{:?}", t.values))).collect();
        let want: Vec<(Tid, String)> = [1, 10, 12].iter().map(|&i| (i as Tid, format!("{:?}", vec![Value::Int(i)]))).collect();
        assert_eq!(got, want);
        assert_eq!(map.len(), 3);
        assert_eq!(map.slot_bounds().1, 13);
        // overlapping runs are refused
        assert!(heap::TupleMap::from_runs(vec![(0, vec![t(0), t(1)], 2), (1, vec![t(1)], 1)]).is_none());
    }
}
